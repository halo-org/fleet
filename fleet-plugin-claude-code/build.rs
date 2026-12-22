//! Bundle the Node adapter only for the guest.

use std::{env, process::Command};

fn main() {
    println!("cargo::rerun-if-changed=runtime");
    println!("cargo::rerun-if-env-changed=FLEET_CLAUDE_CODE_NPM");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("wasm32") {
        return;
    }
    let status = Command::new("node")
        .arg("runtime/build.mjs")
        .arg(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"))
        .status()
        .expect("Claude Code plugin builds require Node and npm");
    assert!(status.success(), "failed to bundle the Claude Code adapter");
}
