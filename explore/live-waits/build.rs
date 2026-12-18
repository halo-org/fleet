use std::{env, fs, path::PathBuf};

// Test the guest change without touching the shipping plugin.
fn main() {
    let src = PathBuf::from("../../fleet-plugin-codemode/src");
    println!("cargo:rerun-if-changed={}", src.display());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::copy(src.join("prelude.js"), out.join("prelude.js")).unwrap();
    let mut script = fs::read_to_string(src.join("script.rs")).unwrap();
    // Keep polling the other operations while only activating consumption at the head.
    for (from, to) in [
        (
            "let mut running = FuturesOrdered::new();",
            "let mut running = FuturesOrdered::new(); let mut gates = VecDeque::new();",
        ),
        (
            "running.push_back(async move { (call.pending, started.finish().await) });",
            r#"
            let gate = if matches!(started, replay::Started::Wait { .. }) {
                Some(tokio::sync::oneshot::channel())
            } else { None };
            let (open, ready) = gate.unzip();
            gates.push_back(open);
            running.push_back(async move {
                if let Some(ready) = ready { ready.await.unwrap(); }
                (call.pending, started.finish().await)
            });"#,
        ),
        (
            "let Some((pending, result)) = running.next().await else {",
            r#"
            if let Some(Some(open)) = gates.pop_front() { open.send(()).unwrap(); }
            let Some((pending, result)) = running.next().await else {"#,
        ),
        // Native debug frames are larger than optimized WASM frames.
        ("STACK_LIMIT: usize = 16", "STACK_LIMIT: usize = 256"),
    ] {
        assert_eq!(script.matches(from).count(), 1);
        script = script.replace(from, to);
    }
    fs::write(out.join("script.rs"), script).unwrap();
}
