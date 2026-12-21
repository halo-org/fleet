use super::{component, registry, run};
use crate::{
    Wasm, WasmCapabilities, WasmCommand, WasmComponent, WasmProcessAccess, WasmProvider,
    wasm_registry::login::{Action, Attempt, Phase, Rejection, Reply},
};
use core::{assert_matches, time::Duration};
use futures_util::future;
use serde_json::json;
use std::{env, fs, path::Path};
use tempfile::TempDir;
use tokio::time;

fn load(
    wasm: &Wasm,
    component: &WasmComponent,
    home: &TempDir,
    seconds: u64,
    claude: Option<&str>,
) -> WasmProvider {
    let home = home.path().to_str().unwrap();
    let command = WasmCommand {
        program: claude.unwrap_or("/bin/sh").into(),
        args: if claude.is_some() {
            vec!["auth".into(), "login".into()]
        } else {
            vec![
                "-c".into(),
                include_str!("../../../tests/worker/login.sh").into(),
            ]
        },
        cwd: Some(home.into()),
        inherit_env: false,
        env: vec!["HOME".into()],
    };
    let config = json!({"home": home, "seconds": seconds, "claude": claude});
    wasm.provider(
        component,
        config.as_object().unwrap(),
        WasmCapabilities {
            workers: true,
            process: WasmProcessAccess::Commands(vec![command]),
            ..WasmCapabilities::default()
        },
    )
    .unwrap()
}

async fn status(provider: &WasmProvider) -> Option<Attempt> {
    provider.login(Action::Status).await.unwrap()
}

async fn settled(provider: &WasmProvider, id: &str) -> Phase {
    loop {
        let attempt = status(provider).await.unwrap();
        assert_eq!(attempt.id, id);
        if !matches!(attempt.state, Phase::Pending) {
            return attempt.state;
        }
        time::sleep(Duration::from_millis(10)).await;
    }
}

async fn challenge(provider: &WasmProvider, home: &TempDir, id: &str) -> u32 {
    let phase = settled(provider, id).await;
    assert_matches!(phase, Phase::Challenge(prompt) if prompt.needs_code && prompt.url == "https://fixture.invalid/authorize");
    let starts = fs::read_to_string(home.path().join("starts")).unwrap();
    let pid = starts.lines().last().unwrap().parse().unwrap();
    assert!(Path::new(&format!("/proc/{pid}")).exists());
    pid
}

fn reaped(pid: u32) {
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}

async fn start(provider: &WasmProvider) -> String {
    provider.login(Action::Start).await.unwrap().unwrap().id
}

fn answer(id: &str, pid: u32) -> Action {
    Action::Answer(Reply {
        id: id.into(),
        code: format!("demo-{pid}"),
    })
}

#[test]
fn simultaneous_logins_are_private_and_replies_are_one_shot() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    let first = load(&wasm, &component, &a, 10, None);
    let second = load(&wasm, &component, &b, 10, None);
    let providers = registry(first.clone());
    providers.insert("other", second.clone()).unwrap();
    run(async {
        let alias = providers.get("test").unwrap();
        let (one, two, other) = future::join3(
            first.login(Action::Start),
            alias.login(Action::Start),
            start(&second),
        )
        .await;
        let id = match (one, two) {
            (Ok(Some(attempt)), Err(Rejection::Busy))
            | (Err(Rejection::Busy), Ok(Some(attempt))) => attempt.id,
            _ => panic!("expected exactly one start"),
        };
        assert_ne!(id, other);
        let pid = challenge(&first, &a, &id).await;
        let peer = challenge(&second, &b, &other).await;
        assert_ne!(pid, peer);
        assert_eq!(
            fs::read_to_string(a.path().join("starts")).unwrap(),
            format!("{pid}\n")
        );
        assert_matches!(second.login(answer(&id, peer)).await, Err(Rejection::Stale));
        let invalid = Action::Answer(Reply {
            id: id.clone(),
            code: "a\nb".into(),
        });
        assert_matches!(first.login(invalid).await, Err(Rejection::Invalid));
        assert_eq!(challenge(&alias, &a, &id).await, pid);

        let (one, two) =
            future::join(first.login(answer(&id, pid)), alias.login(answer(&id, pid))).await;
        assert_matches!(
            (one, two),
            (Ok(_), Err(Rejection::Stale)) | (Err(Rejection::Stale), Ok(_))
        );
        assert_matches!(settled(&first, &id).await, Phase::Complete);
        reaped(pid);
        assert_eq!(
            fs::read_to_string(a.path().join("signed-in")).unwrap(),
            format!("{pid}\n")
        );
        assert_eq!(challenge(&second, &b, &other).await, peer);
        second.login(Action::Cancel(other.clone())).await.unwrap();
        assert_matches!(settled(&second, &other).await, Phase::Cancelled);
        reaped(peer);
        assert!(!b.path().join("signed-in").exists());
        providers.shutdown().await;
    });
}

#[test]
fn reload_and_restart_fence_late_replies() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let home = TempDir::new().unwrap();
    let fresh = || load(&wasm, &component, &home, 10, None);
    let (id, pid) = run(async {
        let providers = registry(fresh());
        let old = providers.get("test").unwrap();
        let stale = start(&old).await;
        let pid = challenge(&old, &home, &stale).await;
        providers.remove("test").unwrap().shutdown().await;
        reaped(pid);
        assert_matches!(old.login(Action::Start).await, Err(Rejection::Unavailable));
        providers.insert("test", fresh()).unwrap();
        let replacement = providers.get("test").unwrap();
        assert!(status(&replacement).await.is_none());
        let id = start(&replacement).await;
        let pid = challenge(&replacement, &home, &id).await;
        assert_matches!(
            replacement.login(answer(&stale, pid)).await,
            Err(Rejection::Stale)
        );
        assert_matches!(
            replacement.login(Action::Cancel(stale)).await,
            Err(Rejection::Stale)
        );
        assert_eq!(challenge(&replacement, &home, &id).await, pid);
        providers.shutdown().await;
        reaped(pid);
        (id, pid)
    });

    run(async {
        let restarted = registry(fresh());
        let provider = restarted.get("test").unwrap();
        assert_matches!(
            provider.login(answer(&id, pid)).await,
            Err(Rejection::Stale)
        );
        assert!(status(&provider).await.is_none());
        assert!(!home.path().join("signed-in").exists());
        assert_eq!(
            fs::read_to_string(home.path().join("starts"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        restarted.shutdown().await;
    });
}

#[test]
fn abandoned_login_expires_without_polling_and_retires() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let home = TempDir::new().unwrap();
    let provider = load(&wasm, &component, &home, 2, None);
    run(async {
        let id = start(&provider).await;
        let pid = challenge(&provider, &home, &id).await;
        super::wait_for_exit(pid).await;
        assert_matches!(settled(&provider, &id).await, Phase::Expired);
        assert_matches!(
            provider.login(answer(&id, pid)).await,
            Err(Rejection::Stale)
        );
        let retry = start(&provider).await;
        let pid = challenge(&provider, &home, &retry).await;
        assert_matches!(
            provider.login(answer(&id, pid)).await,
            Err(Rejection::Stale)
        );
        provider
            .login(Action::Answer(Reply {
                id: retry.clone(),
                code: "wrong".into(),
            }))
            .await
            .unwrap();
        assert_matches!(settled(&provider, &retry).await, Phase::Failed);
        reaped(pid);
        time::sleep(Duration::from_secs(3)).await;
        assert!(status(&provider).await.is_none());
        provider.shutdown().await;
    });
}

#[test]
#[ignore = "only via the isolated prompt script; never submit a code"]
fn isolated_claude_prompt() {
    let uid_map = fs::read_to_string("/proc/self/uid_map").unwrap();
    assert_matches!(
        uid_map.split_whitespace().collect::<Vec<_>>().as_slice(),
        ["0", _, "1"]
    );
    let net = fs::read_to_string("/proc/net/dev").unwrap();
    let links: Vec<_> = net
        .lines()
        .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim()))
        .collect();
    assert_eq!(links, ["lo"]);
    let cli = env::var("FLEET_TEST_CLAUDE").unwrap();
    let home = TempDir::new_in(env::var("HOME").unwrap()).unwrap();
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let provider = load(&wasm, &component, &home, 10, Some(&cli));
    run(async {
        let id = start(&provider).await;
        let phase = settled(&provider, &id).await;
        provider.shutdown().await;
        assert!(
            matches!(phase, Phase::Cancelled),
            "expected cancellation at the paste prompt"
        );
    });
}
