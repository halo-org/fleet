use crate::{WorkspaceExit, WorkspacesError, WorkspacesErrorKind};
use base64::{Engine as _, engine::general_purpose::STANDARD};

/// A fixed-input command for provisioning and file operations.
pub struct Command {
    pub id: String,
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: Vec<u8>,
    pub timeout_ms: Option<u64>,
    pub output_limit: u64,
}

#[derive(Debug)]
pub struct Output {
    pub exit: WorkspaceExit,
    pub stdout: CapturedOutput,
    pub stderr: CapturedOutput,
}

#[derive(Debug)]
pub struct CapturedOutput {
    pub head: Vec<u8>,
    pub omitted: u64,
    pub tail: Vec<u8>,
}

/// Fences a late start and waits for the timeout watchdog to signal the command's group.
pub const CANCEL: &str = r#"d=/tmp/fleet-exec-$1
mkdir -m 700 -- "$d.stop" 2>/dev/null || [ -d "$d.stop" ] || exit 1
if [ -d "$d" ]; then
    exec 8<"$d" || { [ ! -d "$d" ]; exit; }
    flock -w 5 8 || { echo 'command did not acknowledge cancellation' >&2; exit 1; }
    if [ -S "$d/input" ]; then rm -f -- "$d/input" || exit 1; fi
    if [ ! -p "$d/stop" ]; then rmdir -- "$d" 2>/dev/null || [ ! -d "$d" ] || exit 1; fi
fi
if [ -p "$d/stop" ]; then
    exec 9<>"$d/stop" || { [ ! -p "$d/stop" ]; exit; }
    printf '\n' >&9 || exit 1
    flock -w 5 9 || { echo 'command did not acknowledge cancellation' >&2; exit 1; }
    rm -rf -- "$d"
fi"#;

/// Reads the command from standard input, runs it and reports buffered output.
///
/// Exports variables with a builtin so their values stay out of process arguments. Unsetting them
/// first keeps special shell variables from altering their values.
/// Prints keepalive lines while the command runs so idle connections stay open.
/// The wrapper and watchdog hold the pipe lock. A leftover pipe without owners cannot stall
/// cancellation. Install exit traps after spawning helpers so they cannot inherit cleanup.
pub const SCRIPT: &str = r#"set -m
IFS= read -r -d '' t; IFS= read -r -d '' l; IFS= read -r -d '' c
IFS= read -r -d '' n; e=(); for ((i=0;i<n;i++)); do IFS= read -r -d '' v; e+=("$v"); done
IFS= read -r -d '' n; a=(); for ((i=0;i<n;i++)); do IFS= read -r -d '' v; a+=("$v"); done
IFS= read -r -d '' id
cd -- "$c" || exit 1
if [ -n "$id" ]; then
    d=/tmp/fleet-exec-$id
    mkdir -m 700 -- "$d" || exit 1
    mkfifo -m 600 "$d/stop" && exec 9<>"$d/stop" && flock -n 9 || { rm -rf -- "$d"; exit 1; }
    if [ -d "$d.stop" ]; then rm -rf -- "$d"; exit 1; fi
else
    d=$(mktemp -d) || exit 1
fi
x() { unset -v -- a e "${@%%=*}"; [ "$#" = 0 ] || export -- "$@"; }
(set -- "${a[@]}"; x "${e[@]}" 2>/dev/null || { echo 'could not set environment variables' >&2; exit 125; }; exec env -- "$@") <&0 9>&- >"$d/1" 2>"$d/2" & p=$!
(if [ -z "$t" ]; then
    [ -n "$id" ] || exit 0
    IFS= read -r <&9
elif [ -n "$id" ]; then
    IFS= read -r -t "$t" <&9 || : >"$d/t"
else
    sleep "$t"; : >"$d/t"
fi
kill -KILL -- -"$p"
kill -0 "$$" || rm -rf -- "$d") >/dev/null 2>&1 & w=$!
(while sleep 10; do echo .; done) 9>&- & k=$!
trap 'rm -f -- "$d/1" "$d/2" "$d/t"' EXIT
wait "$p"; s=$?
trap 'rm -rf -- "$d"' EXIT
if [ -n "$t$id" ]; then kill -- -"$w" 2>/dev/null; fi
kill -- -"$k" 2>/dev/null; wait
if [ -e "$d/t" ]; then echo timeout; else echo "exit $s"; fi
for f in "$d/1" "$d/2"; do
z=$(stat -c %s -- "$f"); echo "$z"; h=$((z>l?l-l/2:z)); r=$((z>l?l/2:0))
head -c "$h" -- "$f" | base64 -w0; echo
tail -c +$((z-r+1)) -- "$f" | head -c "$r" | base64 -w0; echo
done
"#;

pub fn query(interpreter: &[&str]) -> String {
    let mut args = vec![
        ("cmd", "bash"),
        ("cmd", "-c"),
        ("cmd", r#"IFS= read -r -d '' script && exec "$@" "$script""#),
        ("cmd", "bash"),
    ];
    args.extend(interpreter.iter().map(|arg| ("cmd", *arg)));
    args.push(("stdin", "true"));
    crate::sprites::query(&args)
}

pub fn body(command: Command, cwd: &str) -> Result<Vec<u8>, WorkspacesError> {
    if command.program.contains('=') {
        return Err(crate::error(
            WorkspacesErrorKind::Other,
            "program must not contain '='",
        ));
    }
    if let Some((name, _)) = command
        .env
        .iter()
        .find(|(name, _)| !crate::exec::valid_name(name))
    {
        return Err(crate::error(
            WorkspacesErrorKind::Other,
            format!("environment variable names must be shell variable names: {name}"),
        ));
    }
    let timeout = command.timeout_ms.map_or_else(String::new, |ms| {
        format!("{}.{:03}", ms.div_euclid(1000), ms.rem_euclid(1000))
    });
    let mut fields = vec![
        timeout,
        command
            .output_limit
            .min(i64::MAX.unsigned_abs())
            .to_string(),
        cwd.to_owned(),
        command.env.len().to_string(),
    ];
    fields.extend(
        command
            .env
            .into_iter()
            .map(|(name, value)| format!("{name}={value}")),
    );
    fields.push(command.args.len().saturating_add(1).to_string());
    fields.push(command.program);
    fields.extend(command.args);
    fields.push(command.id);
    if fields.iter().any(|field| field.contains('\0')) {
        return Err(crate::error(
            WorkspacesErrorKind::Other,
            "commands must not contain null bytes",
        ));
    }
    let mut body = Vec::new();
    for field in fields {
        body.extend(field.into_bytes());
        body.push(0);
    }
    body.extend(command.stdin);
    Ok(body)
}

/// Returns whether a name can be exported by the shell.
pub fn valid_name(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Parses the wrapper's output.
///
/// Reports a command as timed out without output when Sprites ends its exec first.
pub fn parse(response: &[u8]) -> Result<Output, WorkspacesError> {
    let (stdout, stderr) = demultiplex(response);
    if let Some(output) = output(&stdout) {
        return Ok(output);
    }
    if stderr.trim_ascii() == b"exec_timeout" {
        let empty = || CapturedOutput {
            head: Vec::new(),
            omitted: 0,
            tail: Vec::new(),
        };
        return Ok(Output {
            exit: WorkspaceExit::TimedOut,
            stdout: empty(),
            stderr: empty(),
        });
    }
    Err(crate::error(
        WorkspacesErrorKind::Other,
        format!(
            "Sprites command wrapper failed: {}",
            String::from_utf8_lossy(&stderr).trim(),
        ),
    ))
}

fn demultiplex(response: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut channel = None;
    for &byte in response {
        match byte {
            1 => channel = Some(&mut stdout),
            2 => channel = Some(&mut stderr),
            3 => break,
            byte => {
                if let Some(channel) = &mut channel {
                    channel.push(byte);
                }
            }
        }
    }
    (stdout, stderr)
}

fn output(stdout: &[u8]) -> Option<Output> {
    let stdout = str::from_utf8(stdout).ok()?;
    let mut lines = stdout.split('\n').skip_while(|line| *line == ".");
    let exit = match lines.next()? {
        "timeout" => WorkspaceExit::TimedOut,
        line => WorkspaceExit::Code(line.strip_prefix("exit ")?.parse().ok()?),
    };
    let mut captured = || {
        let size: u64 = lines.next()?.parse().ok()?;
        let head = STANDARD.decode(lines.next()?).ok()?;
        let tail = STANDARD.decode(lines.next()?).ok()?;
        let retained = u64::try_from(head.len().saturating_add(tail.len())).ok()?;
        Some(CapturedOutput {
            head,
            omitted: size.saturating_sub(retained),
            tail,
        })
    };
    Some(Output {
        exit,
        stdout: captured()?,
        stderr: captured()?,
    })
}

/// Runs a command through the wrapper with local bash and returns its output as Sprites would.
#[cfg(test)]
pub fn local(command: Command, cwd: &str) -> Vec<u8> {
    use std::{
        io::Write as _,
        process::{Command, Stdio},
    };

    let mut bash = Command::new("bash")
        .args(["-c", SCRIPT, "bash"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = bash.stdin.take().unwrap();
    stdin.write_all(&body(command, cwd).unwrap()).unwrap();
    drop(stdin);
    [&[1], bash.wait_with_output().unwrap().stdout.as_slice()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> Command {
        Command {
            id: "1".into(),
            program: "printf".into(),
            args: vec!["%s\n".into(), "a b".into()],
            env: vec![("NAME".into(), "a=b".into())],
            stdin: b"input".to_vec(),
            timeout_ms: Some(1500),
            output_limit: 100,
        }
    }

    #[test]
    fn body_encodes_fields_before_stdin() {
        let body = body(command(), "/home/sprite").unwrap();

        assert_eq!(
            body,
            b"1.500\x00100\x00/home/sprite\x001\x00NAME=a=b\x003\x00printf\x00%s\n\x00a b\x001\x00input",
        );
    }

    #[test]
    fn body_distinguishes_no_deadline_from_an_immediate_timeout() {
        let mut cmd = command();
        cmd.timeout_ms = None;
        let unbounded = body(cmd, "/").unwrap();
        let mut cmd = command();
        cmd.timeout_ms = Some(0);
        let immediate = body(cmd, "/").unwrap();

        assert!(unbounded.starts_with(b"\0"));
        assert!(immediate.starts_with(b"0.000\0"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wrapper_waits_for_a_command_without_a_deadline() {
        let command = Command {
            id: String::new(),
            program: "sleep".into(),
            args: vec!["0.1".into()],
            timeout_ms: None,
            ..command()
        };

        let output = parse(&local(command, "/")).unwrap();

        assert!(matches!(output.exit, WorkspaceExit::Code(0)));
    }

    #[test]
    fn body_limits_output_to_shell_integers() {
        let mut command = command();
        command.output_limit = u64::MAX;

        let body = body(command, "/home/sprite").unwrap();

        assert!(body.starts_with(b"1.500\x009223372036854775807\x00"));
    }

    #[test]
    fn body_rejects_ambiguous_commands() {
        let mut nul = command();
        nul.args.push("\0".into());
        let mut value = command();
        value.env.push(("A".into(), "\0".into()));
        let mut program = command();
        program.program = "A=b".into();
        let mut assignment = command();
        assignment.env.push(("A=b".into(), "c".into()));
        let mut name = command();
        name.env.push(("A-B".into(), "c".into()));

        for command in [nul, value, program, assignment, name] {
            let error = body(command, "/home/sprite").unwrap_err();

            assert!(matches!(error.kind, WorkspacesErrorKind::Other));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_after_the_sprite_lost_its_processes_clears_the_pipe() {
        use std::{fs, process::Command as Program};

        let id = format!("stale-{}", std::process::id());
        let directory = format!("/tmp/fleet-exec-{id}");
        fs::create_dir(&directory).unwrap();
        let pipe = Program::new("mkfifo")
            .arg(format!("{directory}/stop"))
            .status()
            .unwrap();
        assert!(pipe.success());

        let status = Program::new("bash")
            .args(["-c", CANCEL, "bash", &id])
            .status()
            .unwrap();

        assert!(status.success());
        assert!(!fs::exists(&directory).unwrap());
        fs::remove_dir(format!("{directory}.stop")).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_after_the_sprite_lost_its_processes_clears_the_directory() {
        use std::{fs, os::unix::net::UnixListener, process::Command as Program};

        for mode in ["closed", "piped"] {
            let id = format!("{mode}-{}", std::process::id());
            let directory = format!("/tmp/fleet-exec-{id}");
            fs::create_dir(&directory).unwrap();
            if mode == "piped" {
                drop(UnixListener::bind(format!("{directory}/input")).unwrap());
            }
            for _ in 0..2 {
                let status = Program::new("bash")
                    .args(["-c", CANCEL, "bash", &id])
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            assert!(!fs::exists(&directory).unwrap());
            fs::remove_dir(format!("{directory}.stop")).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_stops_the_group_and_fences_late_starts() {
        use core::time::Duration;
        use std::{fs, process::Command as Program, thread};

        let id = format!("test-{}", std::process::id());
        let directory = format!("/tmp/fleet-exec-{id}-test");
        fs::create_dir(&directory).unwrap();
        let run = || Command {
            id: id.clone(),
            program: "bash".into(),
            args: vec![
                "-c".into(),
                "(touch started; sleep 1; touch finished) & wait".into(),
            ],
            timeout_ms: Some(5000),
            ..command()
        };
        let cancel = || {
            let status = Program::new("bash")
                .args(["-c", CANCEL, "bash", &id])
                .status()
                .unwrap();
            assert!(status.success());
        };

        let first = run();
        let cwd = directory.clone();
        let running = thread::spawn(move || local(first, &cwd));
        let started = format!("{directory}/started");
        while !fs::exists(&started).unwrap() {
            assert!(!running.is_finished());
            thread::sleep(Duration::from_millis(10));
        }
        cancel();
        let result = parse(&running.join().unwrap()).unwrap();
        assert!(matches!(result.exit, WorkspaceExit::Code(137)));
        cancel();
        fs::remove_file(&started).unwrap();
        let late = local(run(), &directory);
        assert!(parse(&late).is_err());
        thread::sleep(Duration::from_millis(1100));
        assert!(!fs::exists(&started).unwrap());
        assert!(!fs::exists(format!("{directory}/finished")).unwrap());
        fs::remove_dir(directory).unwrap();
        fs::remove_dir(format!("/tmp/fleet-exec-{id}.stop")).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn script_passes_env_unchanged() {
        let mut command = command();
        command.program = "printenv".into();
        command.env = [
            ("SECRET", "'$(a)\"\n=`b`"),
            ("LC_ALL", "secret"),
            ("OPTIND", "0007"),
            ("RANDOM", "1"),
            ("a", "b"),
            ("e", "f"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        command.args = command.env.iter().map(|(name, _)| name.clone()).collect();

        let output = parse(&local(command, "/")).unwrap();

        assert!(matches!(output.exit, WorkspaceExit::Code(0)));
        assert_eq!(
            String::from_utf8(output.stdout.head).unwrap(),
            "'$(a)\"\n=`b`\nsecret\n0007\n1\nb\nf\n",
        );
        assert_eq!(output.stderr.head, b"");
    }

    #[test]
    fn parse_reads_buffered_output() {
        let response = b"\x01.\n\x01.\nexit 2\n9\n\x01aGVs\nbG8=\n4\nb29wcw==\n\n\x02noise\x03\x00";

        let output = parse(response).unwrap();

        assert!(matches!(output.exit, WorkspaceExit::Code(2)));
        assert_eq!(output.stdout.head, b"hel");
        assert_eq!(output.stdout.omitted, 4);
        assert_eq!(output.stdout.tail, b"lo");
        assert_eq!(output.stderr.head, b"oops");
        assert_eq!(output.stderr.omitted, 0);
    }

    #[test]
    fn parse_reports_timeouts() {
        let response = b"\x01timeout\n0\n\n\n0\n\n\n\x03\x00";

        let output = parse(response).unwrap();

        assert!(matches!(output.exit, WorkspaceExit::TimedOut));
        assert_eq!(output.stdout.head, b"");
    }

    #[test]
    fn parse_reports_exec_timeouts_as_timeouts() {
        let responses: [&[u8]; 2] = [
            b"\x02exec_timeout\x03\x01",
            b"\x01.\n.\n\x02exec_timeout\x03\x01",
        ];

        for response in responses {
            let output = parse(response).unwrap();

            assert!(matches!(output.exit, WorkspaceExit::TimedOut));
            assert_eq!(output.stdout.head, b"");
            assert_eq!(output.stderr.head, b"");
        }
    }

    #[test]
    fn parse_reports_wrapper_errors() {
        let response = b"\x02bash: cd: /missing: No such file or directory\n\x03\x01";

        let error = parse(response).unwrap_err();

        assert!(matches!(error.kind, WorkspacesErrorKind::Other));
        assert_eq!(
            error.message,
            "Sprites command wrapper failed: bash: cd: /missing: No such file or directory",
        );
    }
}
