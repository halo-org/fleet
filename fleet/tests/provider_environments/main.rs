//! Scratch prototype for one private execution environment per provider.

#![cfg(test)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "the host and catalog guards pin the approved backend through each operation"
)]

mod fake;
mod host;
mod sprites;

use fake::Fake;
use fleet_kit::{WorkspaceCommand, WorkspaceExit, WorkspacesErrorKind};
use futures_util::FutureExt as _;
use host::{Failure, Grants, Host, Records, Sprites, Target};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn approved() -> Grants {
    serde_json::from_value(json!({
        "environment": { "provider": "dev", "version": "7" }
    }))
    .unwrap()
}

fn target(version: &str) -> Target {
    Target {
        provider: "dev".into(),
        version: version.into(),
    }
}

fn backend<W>(workspaces: W, version: &str) -> Sprites<W> {
    Sprites {
        target: target(version),
        private_scope: Some("dev-installation/org-a".into()),
        workspaces,
    }
}

fn command() -> WorkspaceCommand {
    WorkspaceCommand {
        id: "login".into(),
        program: "cli".into(),
        args: vec!["login".into()],
        env: BTreeMap::new(),
        cwd: None,
        stdin: vec![],
        timeout_ms: 10_000,
        output_limit: 1024,
    }
}

#[test]
fn approval_is_not_a_workspace_config() {
    let workspaces = Arc::new(Fake::default());
    let host = Host::new(Records::default(), backend(workspaces.clone(), "7"));
    host.put(
        "personal",
        "claude",
        serde_json::from_value(json!({})).unwrap(),
    )
    .unwrap();
    assert!(matches!(host.access("personal"), Err(Failure::Denied)));
    for extra in [
        json!({ "agent_id": "19" }),
        json!({ "id": "19" }),
        json!({ "sprite": "team" }),
        json!({ "setup": "install" }),
        json!({ "env": { "TOKEN": { "connection": "github" } } }),
        json!({ "config": { "sprite": "team" } }),
    ] {
        let mut target = json!({ "provider": "dev", "version": "7" });
        target
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(serde_json::from_value::<Grants>(json!({ "environment": target })).is_err());
    }
    let error = host.put("dev", "claude", approved()).unwrap_err();
    assert_eq!(error, Failure::Denied);
    let mut ordinary = backend(workspaces.clone(), "7");
    ordinary.private_scope = None;
    host.replace_backend(Some(ordinary)).unwrap();
    let error = host.put("personal", "claude", approved()).unwrap_err();
    assert_eq!(error, Failure::Denied);
    host.replace_backend(Some(backend(workspaces.clone(), "7")))
        .unwrap();
    host.put("personal", "claude", approved()).unwrap();
    assert!(workspaces.opened.lock().unwrap().is_empty());
}

#[test]
fn the_host_supplies_the_context_and_forwards_retry() {
    run(async {
        let workspaces = Arc::new(Fake::default());
        let host = Host::new(Records::default(), backend(workspaces.clone(), "7"));
        host.put("personal", "claude", approved()).unwrap();
        let access = host.access("personal").unwrap();
        let mut command = command();
        command
            .env
            .insert("TOKEN".into(), r#"{"connection":"github"}"#.into());
        let output = access.exec(false, &command).await.unwrap();
        let error = access.exec(true, &command).await.unwrap_err();

        assert_eq!(output.exit, WorkspaceExit::Code(0));
        assert_eq!(
            error,
            Failure::Workspace(fake::Error(WorkspacesErrorKind::UnsafeToRetry))
        );
        let opened = workspaces.opened.lock().unwrap().clone();
        assert_eq!(opened[0].workspace.name.as_ref(), "dev:default");
        assert!(opened[0].workspace.config.is_empty());
        assert_eq!(opened[0], opened[1]);
        assert_eq!(
            *workspaces.ran.lock().unwrap(),
            [(opened[0].clone(), command)]
        );
    });
}

#[test]
fn agent_ids_and_explicit_sprite_names_cannot_alias_private_environments() {
    let workspaces = Arc::new(Fake::default());
    let host = Host::new(Records::default(), backend(workspaces.clone(), "7"));
    host.put("personal", "claude", approved()).unwrap();
    run(host.access("personal").unwrap().exec(false, &command())).unwrap();
    let mut forged = workspaces.opened.lock().unwrap()[0].clone();
    forged.agent_id = 19.into();
    forged.workspace.name = "another_alias:default".into();
    let alias = backend(workspaces.clone(), "9");
    let error = run(alias.agent_exec(&forged, &command())).unwrap_err();
    assert_eq!(error, Failure::Denied);

    let name = format!("fleet-{:032x}", u128::from(forged.id));
    forged.id = 19.into();
    forged.workspace.config.insert("sprite".into(), name.into());
    let error = run(alias.agent_exec(&forged, &command())).unwrap_err();
    assert_eq!(error, Failure::Denied);
    assert_eq!(workspaces.ran.lock().unwrap().len(), 1);
}

#[test]
fn stable_across_edits_and_restart_but_not_shared_by_plugin_or_recreated_owner() {
    run(async {
        let workspaces = Arc::new(Fake::default());
        let host = Host::new(Records::default(), backend(workspaces.clone(), "7"));
        host.put("personal", "claude", approved()).unwrap();
        let old = host.access("personal").unwrap();
        old.exec(false, &command()).await.unwrap();
        host.put("personal", "claude", approved()).unwrap();
        let error = old.exec(false, &command()).await.unwrap_err();
        assert_eq!(error, Failure::Denied);
        let saved = host.snapshot();
        drop(host);

        let host = Host::new(
            serde_json::from_slice(&saved).unwrap(),
            backend(workspaces.clone(), "7"),
        );
        let current = host.access("personal").unwrap();
        current.exec(false, &command()).await.unwrap();
        host.put("work", "claude", approved()).unwrap();
        host.access("work")
            .unwrap()
            .exec(false, &command())
            .await
            .unwrap();
        host.put("personal", "agy", approved()).unwrap();
        host.access("personal")
            .unwrap()
            .exec(false, &command())
            .await
            .unwrap();
        host.delete("personal").unwrap();
        host.put("personal", "claude", approved()).unwrap();
        host.access("personal")
            .unwrap()
            .exec(false, &command())
            .await
            .unwrap();
        let error = current.exec(false, &command()).await.unwrap_err();
        assert_eq!(error, Failure::Denied);

        let opened = workspaces.opened.lock().unwrap();
        assert_eq!(opened[0], opened[1]);
        let ids: BTreeSet<_> = opened.iter().map(|context| context.id).collect();
        drop(opened);
        assert_eq!(ids.len(), 4);
    });
}

#[test]
fn only_detached_environments_can_be_purged_even_after_restart_and_failure() {
    run(async {
        let workspaces = Arc::new(Fake::default());
        let host = Host::new(Records::default(), backend(workspaces.clone(), "7"));
        host.put("work", "agy", approved()).unwrap();
        let access = host.access("work").unwrap();
        access.exec(false, &command()).await.unwrap();
        let original = workspaces.opened.lock().unwrap()[0].clone();
        let error = host.purge(original.id, &target("7")).await.unwrap_err();
        assert_eq!(error, Failure::Denied);
        host.delete("work").unwrap();
        let error = access.exec(false, &command()).await.unwrap_err();
        assert_eq!(error, Failure::Denied);
        assert!(workspaces.released.lock().unwrap().is_empty());
        *workspaces.fail_release.lock().unwrap() = true;
        let error = host.purge(original.id, &target("7")).await.unwrap_err();
        assert_eq!(
            error,
            Failure::Workspace(fake::Error(WorkspacesErrorKind::Other))
        );
        let saved = host.snapshot();
        drop(host);

        *workspaces.fail_release.lock().unwrap() = false;
        let host = Host::new(
            serde_json::from_slice(&saved).unwrap(),
            backend(workspaces.clone(), "7"),
        );
        host.put("work", "agy", approved()).unwrap();
        host.replace_backend(Some(backend(workspaces.clone(), "8")))
            .unwrap();
        let error = host.purge(original.id, &target("7")).await.unwrap_err();
        assert_eq!(error, Failure::BackendChanged);
        host.purge(original.id, &target("8")).await.unwrap();
        assert_eq!(
            *workspaces.released.lock().unwrap(),
            [original.clone(), original]
        );
        assert_eq!(workspaces.opened.lock().unwrap().len(), 1);
    });
}

#[test]
fn deleting_or_replacing_the_backend_never_redirects_access_or_cleanup() {
    run(async {
        let original = Arc::new(Fake::default());
        let host = Host::new(Records::default(), backend(original.clone(), "7"));
        host.put("personal", "claude", approved()).unwrap();
        let access = host.access("personal").unwrap();
        access.exec(false, &command()).await.unwrap();
        let id = original.opened.lock().unwrap()[0].id;
        host.replace_backend(None).unwrap();
        let error = access.exec(false, &command()).await.unwrap_err();
        assert_eq!(error, Failure::BackendChanged);

        let other = Arc::new(Fake::default());
        let mut replacement = backend(other.clone(), "8");
        replacement.private_scope = Some("new-installation/org-b".into());
        host.replace_backend(Some(replacement)).unwrap();
        let error = access.exec(false, &command()).await.unwrap_err();
        assert_eq!(error, Failure::BackendChanged);
        let error = host.put("personal", "claude", approved()).unwrap_err();
        assert_eq!(error, Failure::BackendChanged);
        let reapproved = serde_json::from_value(json!({
            "environment": { "provider": "dev", "version": "8" }
        }))
        .unwrap();
        host.put("personal", "claude", reapproved).unwrap();
        let error = host.purge(id, &target("8")).await.unwrap_err();
        assert_eq!(error, Failure::BackendChanged);
        assert!(other.opened.lock().unwrap().is_empty());
        assert!(other.released.lock().unwrap().is_empty());
        host.access("personal")
            .unwrap()
            .exec(false, &command())
            .await
            .unwrap();
        assert_ne!(other.opened.lock().unwrap()[0].id, id);
    });
}

#[test]
fn reapproval_after_an_edit_keeps_the_vm_but_an_account_change_blocks_use() {
    run(async {
        let workspaces = Arc::new(Fake::default());
        let host = Host::new(Records::default(), backend(workspaces.clone(), "7"));
        host.put("work", "agy", approved()).unwrap();
        let old = host.access("work").unwrap();
        old.exec(false, &command()).await.unwrap();
        host.replace_backend(Some(backend(workspaces.clone(), "8")))
            .unwrap();
        let error = old.exec(false, &command()).await.unwrap_err();
        assert_eq!(error, Failure::BackendChanged);

        let grants = serde_json::from_value(json!({"environment": target("8")})).unwrap();
        host.put("work", "agy", grants).unwrap();
        let current = host.access("work").unwrap();
        current.exec(false, &command()).await.unwrap();
        let opened = workspaces.opened.lock().unwrap().clone();
        assert_eq!(opened[0], opened[1]);

        let mut changed = backend(workspaces, "8");
        changed.private_scope = Some("dev-installation/org-b".into());
        host.replace_backend(Some(changed)).unwrap();
        let error = current.exec(false, &command()).await.unwrap_err();
        assert_eq!(error, Failure::BackendChanged);
    });
}

#[test]
fn cannot_swap_or_delete_mid_operation() {
    run(async {
        let workspaces = Arc::new(Fake::default());
        let (resume, pause) = tokio::sync::oneshot::channel();
        *workspaces.pause.lock().unwrap() = Some(pause);
        let host = Host::new(Records::default(), backend(workspaces, "7"));
        host.put("work", "agy", approved()).unwrap();
        let access = host.access("work").unwrap();
        let command = command();
        let mut operation = core::pin::pin!(access.exec(false, &command));
        assert!(operation.as_mut().now_or_never().is_none());
        let error = host.delete("work").unwrap_err();
        assert_eq!(error, Failure::Busy);
        let error = host.replace_backend(None).unwrap_err();
        assert_eq!(error, Failure::Busy);
        resume.send(()).unwrap();
        operation.await.unwrap();
        host.delete("work").unwrap();
    });
}
