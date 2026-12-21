//! The only commands the fixture will accept, shared with the model driver.

use super::Command;

pub const ID: &str = "call:secret";
pub const SECRET: &str = "quote'\"$()`=\n&%é";

pub fn command(mode: &str) -> Command {
    let (program, args) = if mode == "bash" {
        (
            "bash",
            vec![
                "-c",
                r#"exec 2>&1; exec "$0" "$@""#,
                "bash",
                "-c",
                "read -r x && exit 8; echo 'done' >&2",
            ],
        )
    } else {
        ("python3", vec!["-I", "-S", "peer.py", mode, SECRET])
    };
    Command {
        id: ID.into(),
        program: program.into(),
        args: args.into_iter().map(str::to_owned).collect(),
        env: vec![("TOKEN".into(), SECRET.into())],
        cwd: Some("process".into()),
        timeout_ms: if matches!(mode, "timeout" | "orphan") {
            800
        } else {
            15_000
        },
    }
}
