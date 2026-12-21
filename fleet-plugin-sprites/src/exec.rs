use crate::{
    WorkspaceCommand, WorkspaceEvent, WorkspaceExit, WorkspacesError, WorkspacesErrorKind,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};

/// Private captures for file operations and provisioning, not workspace exec.
#[derive(Debug)]
pub struct CapturedCommand {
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
if [ -p "$d/stop" ]; then
    exec 9<>"$d/stop" || { [ ! -p "$d/stop" ]; exit; }
    printf '\n' >&9 || exit 1
    flock -w 5 9 || { echo 'command did not acknowledge cancellation' >&2; exit 1; }
    rm -rf -- "$d"
fi"#;

/// Reads the command from standard input, runs it and reports its output.
///
/// Exports variables with a builtin so their values stay out of process arguments. Unsetting them
/// first keeps special shell variables from altering their values.
/// Prints keepalive lines while the command runs so idle connections stay open.
/// The wrapper and watchdog hold the pipe lock. A leftover pipe without owners cannot stall
/// cancellation. Install exit traps after spawning helpers so they cannot inherit cleanup.
const SCRIPT: &str = r#"set -m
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
if [ -z "$l" ]; then
    command -v python3 >/dev/null || { echo 'workspace streaming requires python3' >&2; rm -rf -- "$d"; exit 1; }
    mkfifo -m 600 "$d/1" "$d/2" || { rm -rf -- "$d"; exit 1; }
    python3 -IS -c '
import base64, fcntl, os, select, struct, sys, termios
root = sys.argv[1]
pipes = {os.open(root+"/"+tag, os.O_RDWR):tag for tag in ("1", "2")}
def emit(fd, size=16384):
    chunk = os.read(fd, size)
    print(pipes[fd]+base64.b64encode(chunk).decode("ascii"), flush=True)
    return len(chunk)
idle = 0
while not os.path.exists(root+"/done"):
    ready = select.select(list(pipes), [], [], 0.05)[0]
    idle = 0 if ready else idle+1
    if idle == 200:
        print(".", flush=True)
        idle = 0
    for fd in ready:
        emit(fd)
for fd in pipes:
    left, = struct.unpack("i", fcntl.ioctl(fd, termios.FIONREAD, bytes(4)))
    while left:
        left -= emit(fd, min(left, 16384))
' "$d" 9>&- & k=$!
fi
x() { unset -v -- a e "${@%%=*}"; [ "$#" = 0 ] || export -- "$@"; }
(set -- "${a[@]}"; x "${e[@]}" 2>/dev/null || { echo 'could not set environment variables' >&2; exit 125; }; exec env -- "$@") <&0 9>&- >"$d/1" 2>"$d/2" & p=$!
(if [ -n "$id" ]; then
    IFS= read -r -t "$t" <&9 || : >"$d/t"
else
    sleep "$t"; : >"$d/t"
fi
kill -KILL -- -"$p"
kill -0 "$$" || rm -rf -- "$d") >/dev/null 2>&1 & w=$!
if [ -n "$l" ]; then (while sleep 10; do echo .; done) 9>&- & k=$!; fi
trap 'rm -f -- "$d/1" "$d/2" "$d/t"' EXIT
wait "$p"; s=$?
trap 'rm -rf -- "$d"' EXIT
kill -- -"$w" 2>/dev/null
if [ -z "$l" ]; then
    : >"$d/done"
    wait "$k" || exit 1
    if [ -e "$d/t" ]; then echo timeout; else echo "exit $s"; fi
    exit 0
fi
kill -- -"$k" 2>/dev/null; wait
if [ -e "$d/t" ]; then echo timeout; else echo "exit $s"; fi
for f in "$d/1" "$d/2"; do
z=$(stat -c %s -- "$f"); echo "$z"; h=$((z>l?l-l/2:z)); r=$((z>l?l/2:0))
head -c "$h" -- "$f" | base64 -w0; echo
tail -c +$((z-r+1)) -- "$f" | head -c "$r" | base64 -w0; echo
done
"#;

pub fn query() -> String {
    crate::sprites::query(&[
        ("cmd", "bash"),
        ("cmd", "-c"),
        ("cmd", SCRIPT),
        ("cmd", "bash"),
        ("stdin", "true"),
    ])
}

pub fn body(
    command: WorkspaceCommand,
    cwd: &str,
    limit: Option<u64>,
) -> Result<Vec<u8>, WorkspacesError> {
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
    let timeout = format!(
        "{}.{:03}",
        command.timeout_ms.div_euclid(1000),
        command.timeout_ms.rem_euclid(1000),
    );
    let mut fields = vec![
        timeout,
        limit
            .map(|limit| limit.min(i64::MAX.unsigned_abs()).to_string())
            .unwrap_or_default(),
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

/// Legacy channel markers can split any line. Only the mux writes stdout.
#[derive(Default)]
pub struct Decoder {
    channel: u8,
    line: Vec<u8>,
    errors: Vec<u8>,
    exit: Option<WorkspaceExit>,
}

impl Decoder {
    pub fn push(&mut self, byte: u8) -> Result<Option<WorkspaceEvent>, WorkspacesError> {
        if self.channel == 3 {
            return Ok(None);
        }
        if matches!(byte, 1..=3) {
            self.channel = byte;
        } else if self.channel == 2 {
            if self.errors.len() < 4096 {
                self.errors.push(byte);
            }
        } else if self.channel == 1 {
            if self.exit.is_some() || self.line.len() > 24 * 1024 {
                return Err(invalid());
            }
            if byte == b'\n' {
                let event = match self.line.as_slice() {
                    b"." => None,
                    b"timeout" => {
                        self.exit = Some(WorkspaceExit::TimedOut);
                        None
                    }
                    [tag @ (b'1' | b'2'), bytes @ ..] => {
                        let bytes = STANDARD.decode(bytes).map_err(|_| invalid())?;
                        Some(if *tag == b'1' {
                            WorkspaceEvent::Stdout(bytes)
                        } else {
                            WorkspaceEvent::Stderr(bytes)
                        })
                    }
                    line => {
                        let code = str::from_utf8(line)
                            .ok()
                            .and_then(|line| line.strip_prefix("exit "))
                            .and_then(|code| code.parse().ok())
                            .ok_or_else(invalid)?;
                        self.exit = Some(WorkspaceExit::Code(code));
                        None
                    }
                };
                self.line.clear();
                return Ok(event);
            }
            self.line.push(byte);
        }
        Ok(None)
    }

    pub fn finish(self) -> Result<WorkspaceExit, WorkspacesError> {
        if self.errors.trim_ascii() == b"exec_timeout" {
            return Ok(WorkspaceExit::TimedOut);
        }
        self.exit.ok_or_else(|| {
            crate::error(
                WorkspacesErrorKind::Other,
                format!(
                    "Sprites stream ended without exit: {}",
                    String::from_utf8_lossy(&self.errors).trim()
                ),
            )
        })
    }
}

fn invalid() -> WorkspacesError {
    crate::error(WorkspacesErrorKind::Other, "invalid Sprites command record")
}

/// Parses the wrapper's output.
///
/// Reports a command as timed out without output when Sprites ends its exec first.
pub fn parse(response: &[u8]) -> Result<CapturedCommand, WorkspacesError> {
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
        return Ok(CapturedCommand {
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

fn output(stdout: &[u8]) -> Option<CapturedCommand> {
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
    Some(CapturedCommand {
        exit,
        stdout: captured()?,
        stderr: captured()?,
    })
}

/// Runs a command through the wrapper with local bash and returns its output as Sprites would.
#[cfg(test)]
pub fn local(command: WorkspaceCommand, cwd: &str) -> Vec<u8> {
    wrap(command, cwd, Some(u64::MAX))
}

#[cfg(test)]
fn wrap(command: WorkspaceCommand, cwd: &str, limit: Option<u64>) -> Vec<u8> {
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
    stdin
        .write_all(&body(command, cwd, limit).unwrap())
        .unwrap();
    drop(stdin);
    [&[1], bash.wait_with_output().unwrap().stdout.as_slice()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> WorkspaceCommand {
        WorkspaceCommand {
            id: "1".into(),
            program: "printf".into(),
            args: vec!["%s\n".into(), "a b".into()],
            env: vec![("NAME".into(), "a=b".into())],
            cwd: None,
            stdin: b"input".to_vec(),
            timeout_ms: 1500,
        }
    }

    #[test]
    fn query_passes_script_as_an_argument() {
        let query = query();

        assert!(query.starts_with("cmd=bash&cmd=-c&cmd=set%20-m%0AIFS%3D%20read"));
        assert!(query.ends_with("&cmd=bash&stdin=true"));
    }

    #[test]
    fn body_encodes_fields_before_stdin() {
        let body = body(command(), "/home/sprite", Some(100)).unwrap();

        assert_eq!(
            body,
            b"1.500\x00100\x00/home/sprite\x001\x00NAME=a=b\x003\x00printf\x00%s\n\x00a b\x001\x00input",
        );
    }

    #[test]
    fn body_limits_output_to_shell_integers() {
        let body = body(command(), "/home/sprite", Some(u64::MAX)).unwrap();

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
            let error = body(command, "/home/sprite", None).unwrap_err();

            assert!(matches!(error.kind, WorkspacesErrorKind::Other));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_after_the_sprite_lost_its_processes_clears_the_pipe() {
        use std::{fs, process::Command};

        let id = format!("stale-{}", std::process::id());
        let directory = format!("/tmp/fleet-exec-{id}");
        fs::create_dir(&directory).unwrap();
        let pipe = Command::new("mkfifo")
            .arg(format!("{directory}/stop"))
            .status()
            .unwrap();
        assert!(pipe.success());

        let status = Command::new("bash")
            .args(["-c", CANCEL, "bash", &id])
            .status()
            .unwrap();

        assert!(status.success());
        assert!(!fs::exists(&directory).unwrap());
        fs::remove_dir(format!("{directory}.stop")).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_stops_the_group_and_fences_late_starts() {
        use core::time::Duration;
        use std::{fs, process::Command, thread};

        let id = format!("test-{}", std::process::id());
        let directory = format!("/tmp/fleet-exec-{id}-test");
        fs::create_dir(&directory).unwrap();
        let run = || WorkspaceCommand {
            id: id.clone(),
            program: "bash".into(),
            args: vec![
                "-c".into(),
                "(touch started; sleep 1; touch finished) & wait".into(),
            ],
            timeout_ms: 5000,
            ..command()
        };
        let cancel = || {
            let status = Command::new("bash")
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

    #[cfg(target_os = "linux")]
    #[test]
    fn stream_preserves_binary_output_and_requires_exit() {
        let command = WorkspaceCommand {
            id: format!("stream-{}", std::process::id()),
            program: "bash".into(),
            args: vec![
                "-c".into(),
                "cat; head -c 1048576 /dev/zero >&2; exit 8".into(),
            ],
            stdin: vec![0, 1, 2, 3, 255],
            ..command()
        };
        let mut decoder = Decoder::default();
        let mut stdout = Vec::new();
        let mut errors = 0_usize;
        for chunk in wrap(command, "/", None).chunks(19) {
            decoder.push(1).unwrap();
            for &byte in chunk {
                match decoder.push(byte).unwrap() {
                    Some(WorkspaceEvent::Stdout(bytes)) => stdout.extend(bytes),
                    Some(WorkspaceEvent::Stderr(bytes)) => {
                        errors = errors.saturating_add(bytes.len());
                    }
                    Some(WorkspaceEvent::Exit(_)) => unreachable!(),
                    None => {}
                }
            }
        }
        let exit = decoder.finish().unwrap();
        assert!(matches!(exit, WorkspaceExit::Code(8)));
        assert_eq!(stdout, [0, 1, 2, 3, 255]);
        assert_eq!(errors, 1024 * 1024);

        let mut decoder = Decoder::default();
        for &byte in b"\x011YQ==\nexit 0" {
            decoder.push(byte).unwrap();
        }
        assert!(decoder.finish().is_err());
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
