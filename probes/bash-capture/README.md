# Bounded Bash above a lossless child

**Keep `spawn`, `send(bytes | EOF)`, `next(stdout | stderr | exit)` lossless.** For ordinary Bash, run a small capture command *in the workspace*, before any Wasm or network hop. No output mode on every command, gap event on every reader, second exec API or interception by program name. Other duplex consumers still get every byte. This is a local experiment on `3bf1e09`, not a plugin change.

**Two blockers to a transparent swap:** a hard timeout loses the unreported tail/count, and stopping at shell exit can cut off wanted process-substitution output. If those changes are unacceptable, keep existing capture until resolved. Don't add a truncation mode to the lossless child to paper over lifecycle differences.

Use **one** implementation, not an auto-detect/retry ladder. [Native](capture.c) is my pick if we can provision a trusted executable for Host and the Sprite image. [Inline Python](capture.py) proves the same design without installing a binary, but requires Python in the workspace, adds startup time and can change the shell locale. Where no helper is available, decide **before dispatch** whether the [downstream approach](https://github.com/halo-org/fleet/blob/8aa053662a572d88e72c651740b6d7684986b7b2/fleet-plugin-tools/src/bash/capture.rs) is affordable (e.g. local pipes). Don't silently send unlimited remote output or replay after an uncertain launch.

## Private contract

- Bash selects `capture LIMIT SHELL -c SCRIPT` instead of the [outer merge shell](../../fleet-plugin-tools/src/bash.rs). Script stays one argument. Close stdin normally. The helper spawns that shell in the **same provider-owned group**, merging fd 1 and 2 into one pipe before execution. No PTY, extra session, temp file or daemon.
- stdout = first `ceil(L/2)` bytes flushed as read, then up to `floor(L/2)` non-overlapping last bytes at completion. Keep draining after the prefix. stderr = one ASCII `total signed_status\n` (negative signal). Outer exit must be zero. No delimiters inside binary data or nested base64. Preserve normal exit 143 vs SIGTERM even if the provider would fold them together. Bash can map the latter to its existing termination rendering. For total ≤ L, concatenate into head. Otherwise split at the preview length and omit `total - L`. Keep UTF-8 trimming in Bash.
- [Decoder example](probe.py) checks size, report and wrapper exit. A real consumer must cap **while reading** (L + 26), validate limits before allocation, continuously drain both channels and require terminal success, not EOF. This fixture trusts its own commands. No protection against a hostile workspace, same-length corruption or a stalled reader. The C buffer starts at 128 KiB and grows on demand up to `max(128 KiB, L)` with at most one tail move per half-buffer. Python uses a sliding bytearray. Neither stores the whole stream for unbounded output. Failure to launch the configured shell is a wrapper failure, not a shell exit. Surface bounded diagnostics and don't replay.
- Wait for **shell exit**, not pipe EOF. Check status between reads and at least every 50 ms while idle. On observed exit drain a finite `FIONREAD` snapshot. This includes queued bytes and can include racing descendant writes; it cannot draw an exact boundary at death. Close the pipe even if a descendant still holds it. Later writes may get EPIPE. Both helpers lost `wanted` from `printf start; printf wanted > >(sleep .5; cat)` where today's [Host](../../fleet-plugin-host/src/process.rs) waits for EOF. Conversely, early EOF still requires waiting for status. A simple `head; tee >(wc -c) | tail` pipeline included late bytes (`hite` instead of `hi`) and can wait forever.

## Local evidence

`pipe` = local group + OS pipes, **not** the Wasm bridge. `fixed` = actual [c67a8cb supervisor](https://github.com/halo-org/fleet/blob/c67a8cb6b0bd6ea15ae986df2d3ecdbb30a0fc71/probes/process/run.py) over local pipes with empty fixed input. `old` = current [Sprites SCRIPT](../../fleet-plugin-sprites/src/exec.rs). Both use the wrapper payload format. No HTTP, SDK, remote VM or credentials. [8aa0536](https://github.com/halo-org/fleet/blob/8aa053662a572d88e72c651740b6d7684986b7b2/DUPLEX.md) disables Sprites launches; these two experiments are **not** a working cross-provider Fleet build.

One pair of runs, Linux x86-64, `/usr/bin/python3` 3.14.4. `abc` + 64 MiB zeros + stderr `de`, limit 4,096. Median of three; `:` median of five. Bytes at the local pipe boundary or encoded supervisor response, including the private report, excluding request and HTTP. Wall includes local reading/decoding. CPU is children only. Baseline ranges show run-to-run noise; don't extrapolate latency.

| Path | Bytes | Child CPU ms | Wall ms | `:` wall ms |
|---|---:|---:|---:|---:|
| pipe, raw | 67,108,869 | 42–55 | 65–71 | 7 |
| pipe, inline | 4,107 | 175 | 191 | 101 |
| pipe, native | 4,107 | 112 | 80 | 6 |
| old, spooled | 5,486 | 249–280 | 256–280 | 119–125 |
| fixed, raw | 89,503,438 | 905–974 | 1,149–1,286 | 504–524 |
| fixed, inline | 5,512 | 666 | 754 | 580 |
| fixed, native | 5,512 | 483 | 489 | 567 |

- **~1/16,200 of the fixed raw response**, about the old bandwidth without the full spool. At a separate 16 MiB pre-exit gate, regular files in the private workspace/TMPDIR totaled 16,777,216 logical and allocated bytes on old vs 0 on both source paths. Not a peak RSS or system-wide I/O measurement. Framing cost depends on write sizes and heartbeats. The inline script itself adds ~1.6 KiB per launch.
- Both helpers on both paths: all byte values including NUL, odd/even/zero/one/exact/over limits, merged no-newline `READY` required **before** releasing the command, stdin EOF, nonzero and signaled exits, closed outputs before exit, idle and writing inherited fds. Preview is a prefix, not a rolling live tail or a new model event. Native preserved unset `LC_CTYPE`; inline Python set it to `C.UTF-8` here. Both handled SIGXFSZ and SIGTERM.
- Local group SIGKILL and the actual `c67a8cb` cancel helper after 16 MiB during a flood: no delayed in-group marker. Repeated remote cancel fenced a late start. Supervisor timeout after `READYdiscardedLAST` returned `READY` but **no final tail or count**. On a timeout without a report mark later output unknown. Unlike current Host and the normal Sprites watchdog, this cannot return the partial tail. Don't invent a gap or success. Keep the existing binding, execution ID, checkpoints, timeout/drop/cancel and unsafe-retry handling. Require independent group cleanup, including wrapper failure. Closing the reader is **not** cancellation: after the prefix there may be no write to detect disconnect, even during a flood. Killing just the helper can orphan the command. Escaped groups and service loss aren't solved. `8aa0536` Host kills in-group descendants on normal completion; `c67a8cb` does not. Capture shouldn't decide that policy.
- **Keep `background_after_ms` separate**, even for calls finishing before detach. [LOG and COLLECT](../../fleet-plugin-tools/src/bash/background.rs) ran unchanged over raw local pipes: live shell PID, `.` on stdout, 16,777,221-byte full log, exit 7, five retained bytes and both keep/remove paths. Full logs intentionally cost disk. No bounded wrapper can replace that promise. Today's Sprites SCRIPT also buffers to completion; it cannot deliver a live preview by itself.

## Reproduce offline

Linux, Bash, coreutils, Python 3 with `posix_spawnp`, C11 compiler. The `c67a8cb` git object from `scratch/sprites-process-http` must already be local. The probe reads its two scripts with `git show`. Use trusted sources only.

```sh
cd probes/bash-capture
build=$(mktemp -d)
cc -std=c11 -O2 -pedantic -Wall -Wextra -Wconversion -Werror capture.c -o "$build/capture"
timeout 90 /usr/bin/python3 -Bu probe.py
CAPTURE="$build/capture" timeout 90 /usr/bin/python3 -Bu probe.py
rm -r "$build"
```
