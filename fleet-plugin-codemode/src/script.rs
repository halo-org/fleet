use crate::{
    bindings::{
        exports::fleet::providers::tools::ToolsError,
        fleet::providers::{
            tool_access,
            types::{AgentId, ContentBlock, ToolKey, ToolOutput},
        },
        wasi::clocks::monotonic_clock,
    },
    catalog::{self, Entry},
    replay::{self, Error, Message, Replay, Reply, Request, Response, Ticket},
};
use core::iter;
use fleet_js::{Call, Host, Machine, Operation, Program, Status};
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

const CALL_LIMIT: usize = 64;
const TOO_LONG: &str = "The script computed for too long.";

struct Bindings<'a> {
    entries: &'a [Entry],
    replay: &'a mut Replay,
}

impl Host for Bindings<'_> {
    fn call(&mut self, name: &str, arguments: Vec<Option<String>>) -> Call {
        let mut args = arguments.into_iter();
        let input = args.next().flatten().unwrap_or_else(|| "{}".into());
        match name {
            "__write" => {
                let Ok(line) = serde_json::from_str::<String>(&input) else {
                    return Call::Throw("invalid log entry".into());
                };
                self.replay.log.push(line);
                Call::Return(None)
            }
            "__find" => {
                let Ok(query) = serde_json::from_str::<String>(&input) else {
                    return Call::Throw("invalid search".into());
                };
                self.replay.searches = self.replay.searches.saturating_add(1);
                if query.len() > 1024 || self.replay.searches > 256 {
                    return Call::Throw("Search limit exceeded.".into());
                }
                let limit = args
                    .next()
                    .flatten()
                    .and_then(|t| serde_json::from_str::<f64>(&t).ok())
                    .unwrap_or_default();
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "saturating conversion of the requested count"
                )]
                let limit = limit as usize;
                let found = catalog::search(self.entries, &query, limit)
                    .into_iter()
                    .map(Entry::describe)
                    .collect::<Vec<_>>();
                Call::Return(Some(Value::from(found).to_string()))
            }
            "__message" | "__pause" => Call::Pending(input),
            _ if input.starts_with('{') => Call::Pending(input),
            _ => Call::Throw("A tool takes one object as its input.".into()),
        }
    }
}

fn install(vm: &mut Machine<'_>, entries: &[Entry]) -> Result<(), String> {
    for name in ["__write", "__find", "__message", "__pause"] {
        vm.bind(&[name], name)?;
    }
    for entry in entries {
        match &entry.tool.key {
            ToolKey::Tool(alias) => vm.bind(&["tools", alias], &entry.path)?,
            ToolKey::Toolkit((kit, alias)) => vm.bind(&["tools", kit, alias], &entry.path)?,
        }
    }
    Ok(())
}

fn compile(code: &str) -> Result<Program, String> {
    let prelude = include_str!("prelude.js").replace('\n', " ");
    Program::compile(&format!("{prelude}return (async()=>{{{code}\n}})();"))
}

/// Restores the exact machine or starts the compiled body with a fresh set of bindings.
#[expect(clippy::future_not_send, reason = "local to one component instance")]
pub async fn run(code: &str, agent: AgentId, mut replay: Replay) -> Result<ToolOutput, ToolsError> {
    let mut entries = match tool_access::list().await {
        Ok(tools) => tools.into_iter().map(Entry::new).collect::<Vec<_>>(),
        Err(error) => return Ok(output(replay, Err(Error::from(error).stopped()?.into()))),
    };
    entries.sort_by_key(|e| matches!(e.tool.key, ToolKey::Toolkit(_)));
    let mut paths = entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect::<Vec<_>>();
    paths.sort_unstable();
    let catalog = format!("{:x}", Sha256::digest(Value::from(paths).to_string()));
    if !replay.catalog.is_empty() && catalog != replay.catalog {
        return Ok(output(replay, Err(replay::CONFLICT.stopped()?.into())));
    }
    replay.catalog = catalog;
    let program = match compile(code) {
        Ok(program) => program,
        Err(error) if replay.snapshot.is_empty() => {
            return Ok(output(replay, Err(format!("Uncaught {error}"))));
        }
        Err(error) => return Err(replay::invalid(error)),
    };
    let mut vm = if replay.snapshot.is_empty() {
        let mut vm = Machine::new(&program);
        if let Err(message) = install(&mut vm, &entries) {
            return Ok(output(replay, Err(message)));
        }
        vm
    } else {
        let vm = Machine::restore(&program, &replay.snapshot).map_err(replay::invalid)?;
        replay.snapshot = Vec::new();
        vm
    };
    let mut host = Bindings {
        entries: &entries,
        replay: &mut replay,
    };
    let result = match drive(&mut vm, &mut host, agent).await {
        Ok(result) => result,
        Err(error) => Err(error.stopped()?.into()),
    };
    Ok(output(replay, result))
}

/// Admits requests in script order. Only one queue mutation can be live at a time.
fn admit(op: &Operation, host: &mut Bindings<'_>) -> Result<Request, Error> {
    let state = &mut *host.replay;
    let ticket = state.active.get(&op.id).copied();
    let (request, ticket) = match (op.name.as_str(), ticket) {
        ("__pause", None | Some(Ticket::Sleep(_))) => {
            let ms = serde_json::from_str(&op.input).map_err(|_| replay::CONFLICT)?;
            let until = match ticket {
                Some(Ticket::Sleep(until)) => until,
                _ if ms == 0 => 0,
                _ => replay::deadline(ms),
            };
            (Request::Sleep { ms, until }, Ticket::Sleep(until))
        }
        ("__message", None | Some(Ticket::Message)) => {
            let action =
                serde_json::from_str::<Message>(&op.input).map_err(|_| replay::CONFLICT)?;
            (Request::Message(action), Ticket::Message)
        }
        (path, None | Some(Ticket::Tool(_))) => {
            let entry = host
                .entries
                .iter()
                .find(|e| e.path == path)
                .ok_or(replay::CONFLICT)?;
            let key = if let Some(Ticket::Tool(key)) = ticket {
                key
            } else {
                let key = state.tools;
                state.tools = key.checked_add(1).ok_or(replay::CONFLICT)?;
                key
            };
            (
                Request::Tool(key, entry.tool.key.clone(), op.input.clone()),
                Ticket::Tool(key),
            )
        }
        _ => return Err(replay::CONFLICT),
    };
    state.active.insert(op.id, ticket);
    Ok(request)
}

#[expect(
    clippy::future_not_send,
    reason = "the VM and imports live on the component thread"
)]
async fn checkpoint(vm: &mut Machine<'_>, replay: &mut Replay) -> Result<(), Error> {
    replay.snapshot = vm
        .snapshot()
        .map_err(|_| Error::Stopped("The script exceeded its snapshot limit."))?;
    replay.save().await?;
    replay.snapshot = Vec::new();
    Ok(())
}

/// No newly admitted future is polled before its request is durable. Commit each
/// delivery, including the runnable jobs, before resuming the interpreter.
#[expect(
    clippy::future_not_send,
    reason = "the VM and imports live on the component thread"
)]
async fn drive(
    vm: &mut Machine<'_>,
    host: &mut Bindings<'_>,
    agent: AgentId,
) -> Result<Result<Option<String>, String>, Error> {
    let mut running = FuturesUnordered::new();
    let mut started = BTreeSet::new();
    let mut changing = false;
    loop {
        match vm.run(4096, host) {
            Status::Yielded => continue,
            Status::Complete(text) => return Ok(Ok(text)),
            Status::Failed(message) => return Ok(Err(message)),
            Status::Waiting => (),
        }
        let mut admitted = false;
        for op in vm.pending().take(CALL_LIMIT) {
            let id = op.id;
            if started.contains(&id) {
                continue;
            }
            let request = admit(op, host)?;
            let change = request.changes_message();
            if change && changing {
                continue;
            }
            changing |= change;
            started.insert(id);
            admitted = true;
            running.push(async move { (id, change, request.finish(agent, id).await) });
        }
        let local = host.replay.active.len() == 1
            && matches!(host.replay.active.values().next(), Some(Ticket::Sleep(0)));
        if admitted && !local {
            checkpoint(vm, host.replay).await?;
        }
        let before = monotonic_clock::now();
        let (id, change, result) = running.next().await.ok_or(replay::CONFLICT)?;
        let elapsed = monotonic_clock::now().saturating_sub(before);
        let response = result?;
        started.remove(&id);
        if change {
            changing = false;
        }
        if let Err(message) = deliver(vm, host.replay, &started, elapsed, id, response) {
            return Ok(Err(message));
        }
        if !local {
            checkpoint(vm, host.replay).await?;
        }
    }
}

/// Credit each interval to the operations that shared it. A refresh spends it for all of them.
fn deliver(
    vm: &mut Machine<'_>,
    replay: &mut Replay,
    running: &BTreeSet<u64>,
    elapsed: u64,
    id: u64,
    response: Response,
) -> Result<(), String> {
    replay.active.remove(&id);
    let prior = replay.waited_ns.remove(&id);
    let refresh = match response {
        Response::Slept { ms: 0 } => false,
        Response::Slept { ms } if ms >= 1000 && prior.is_none() => true,
        _ => prior.unwrap_or_default().saturating_add(elapsed) >= 1_000_000_000,
    };
    for &other in running {
        let waited = replay.waited_ns.entry(other).or_default();
        if refresh {
            *waited = 0;
        } else if !matches!(response, Response::Slept { ms: 0 }) {
            *waited = waited.saturating_add(elapsed);
        }
    }
    if refresh {
        replay.checks = 0;
        replay.searches = 0;
        vm.replenish();
    } else if !matches!(response, Response::Tool(_)) {
        replay.checks = replay.checks.saturating_add(1);
        if replay.checks > 5000 {
            return Err(TOO_LONG.into());
        }
    }

    let result = match response {
        Response::Tool(output) => {
            let mut text = Vec::new();
            let mut images = Vec::new();
            for block in output.content {
                match block {
                    ContentBlock::Attachment(a) => images.push(a.into()),
                    ContentBlock::Text(t) => text.push(t),
                }
            }
            if !images.is_empty() {
                replay.attachments.insert(id, images);
            }
            if output.is_error {
                Err(text.join("\n"))
            } else if let Some(json) = output.structured_content {
                Ok(Some(json))
            } else if text.is_empty() {
                Ok(Some("null".into()))
            } else {
                Ok(Some(Value::from(text.join("\n")).to_string()))
            }
        }
        Response::Slept { .. } => Ok(None),
        Response::Reply(Reply::Sent(value)) => Ok(Some(Value::from(value).to_string())),
        Response::Reply(Reply::Changed(value)) => Ok(Some(value.to_string())),
        Response::Reply(Reply::Rejected(error)) => Err(error),
    };
    vm.resolve(
        id,
        result
            .as_ref()
            .map(Option::as_deref)
            .map_err(String::as_str),
    )
}

fn output(mut replay: Replay, result: Result<Option<String>, String>) -> ToolOutput {
    let is_error = result.is_err();
    match result {
        Ok(Some(text)) => replay
            .log
            .push(serde_json::from_str::<String>(&text).unwrap_or(text)),
        Err(message) => replay.log.push(message),
        Ok(None) => (),
    }
    let images = replay
        .attachments
        .into_values()
        .flatten()
        .map(|a| ContentBlock::Attachment(a.into()));
    ToolOutput {
        content: iter::once(ContentBlock::Text(replay.log.join("\n")))
            .chain(images)
            .collect(),
        structured_content: None,
        is_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings::fleet::providers::{tool_access::AgentTool, types::Tool};

    fn watch() -> Entry {
        Entry::new(AgentTool {
            key: ToolKey::Tool("watch".into()),
            definition: Tool {
                name: "watch".into(),
                description: None,
                is_async: false,
                input_schema: "{}".into(),
                output_schema: None,
                extensions: "{}".into(),
            },
            is_hidden: true,
        })
    }

    #[test]
    fn only_omitted_or_undefined_tool_inputs_default_to_an_empty_object() {
        let program = compile(
            r"
            try { tools.watch(() => ({path: 'notes'})); }
            catch (e) {
                await Promise.all([tools.watch(), tools.watch(undefined)]);
                return e.name;
            }
        ",
        )
        .unwrap();
        let entries = [watch()];
        let mut vm = Machine::new(&program);
        install(&mut vm, &entries).unwrap();
        let mut host = Bindings {
            entries: &entries,
            replay: &mut Replay::default(),
        };
        assert_eq!(vm.run(4096, &mut host), Status::Waiting);
        let inputs = vm
            .pending()
            .map(|op| (op.id, op.input.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(inputs, [(0, "{}"), (1, "{}")]);
        let mut vm = Machine::restore(&program, &vm.snapshot().unwrap()).unwrap();
        vm.resolve(0, Ok(None)).unwrap();
        vm.resolve(1, Ok(None)).unwrap();
        assert_eq!(
            vm.run(4096, &mut host),
            Status::Complete(Some(r#""TypeError""#.into()))
        );
    }

    #[test]
    fn resumes_a_monitor_without_reissuing_the_delivered_wait() {
        let program = compile(
            r"
            const monitor = async slot => {
                const {reason} = await tools.watch({slot});
                return agent.send(`${slot}: ${reason}`);
            };
            return Promise.all([monitor(1),monitor(7)]);
        ",
        )
        .unwrap();
        let mut vm = Machine::new(&program);
        let entries = [watch()];
        install(&mut vm, &entries).unwrap();
        let mut replay = Replay {
            catalog: "a".repeat(64),
            ..Replay::default()
        };
        let mut host = Bindings {
            entries: &entries,
            replay: &mut replay,
        };
        assert_eq!(vm.run(4096, &mut host), Status::Waiting);
        for op in vm.pending() {
            assert!(matches!(admit(op, &mut host), Ok(Request::Tool(..))));
        }
        replay.snapshot = vm.snapshot().unwrap();
        let bytes = replay.encode();
        println!("two waiting supervisors: {} checkpoint bytes", bytes.len());
        let mut replay = Replay::decode(&bytes).unwrap();
        let mut vm = Machine::restore(&program, &replay.snapshot).unwrap();
        replay.searches = 256;
        replay.checks = 5000;
        let result = Response::Tool(ToolOutput {
            content: vec![],
            structured_content: Some(r#"{"reason":"refused"}"#.into()),
            is_error: false,
        });
        deliver(
            &mut vm,
            &mut replay,
            &BTreeSet::from([0]),
            3_600_000_000_000,
            1,
            result,
        )
        .unwrap();
        replay.snapshot = vm.snapshot().unwrap();
        let mut replay = Replay::decode(&replay.encode()).unwrap();
        assert_eq!((replay.searches, replay.checks), (0, 0));
        let mut vm = Machine::restore(&program, &replay.snapshot).unwrap();
        let mut host = Bindings {
            entries: &entries,
            replay: &mut replay,
        };
        assert_eq!(vm.run(4096, &mut host), Status::Waiting);
        let mut pending = vm.pending();
        assert!(matches!(
            admit(pending.next().unwrap(), &mut host),
            Ok(Request::Tool(0, ..))
        ));
        let message = pending.next().unwrap();
        assert_eq!(message.id, 2);
        assert_eq!(message.input, r#"{"send":"7: refused"}"#);
        assert!(pending.next().is_none());
    }

    #[test]
    fn concurrent_consumption_waits_spend_shared_time_once_across_restarts() {
        let program =
            compile("return Promise.all(['1', '2', '3'].map(id => agent.consumed(id)))").unwrap();
        let mut vm = Machine::new(&program);
        install(&mut vm, &[]).unwrap();
        let mut replay = Replay::default();
        let mut running = BTreeSet::from([0, 1, 2]);
        for (id, elapsed, checks) in [
            (0, 600_000_000, 1),
            (1, 400_000_000, 0),
            (2, 600_000_000, 1),
        ] {
            let mut host = Bindings {
                entries: &[],
                replay: &mut replay,
            };
            assert_eq!(vm.run(4096, &mut host), Status::Waiting);
            for op in vm.pending() {
                assert!(matches!(
                    admit(op, &mut host),
                    Ok(Request::Message(Message::Consumed(_)))
                ));
            }
            running.remove(&id);
            let response = Response::Reply(Reply::Changed(true));
            deliver(&mut vm, &mut replay, &running, elapsed, id, response).unwrap();
            replay.snapshot = vm.snapshot().unwrap();
            replay = Replay::decode(&replay.encode()).unwrap();
            vm = Machine::restore(&program, &replay.snapshot).unwrap();
            assert_eq!(replay.checks, checks);
        }
        assert_eq!(
            vm.run(4096, &mut ()),
            Status::Complete(Some("[true,true,true]".into()))
        );
    }

    #[test]
    fn short_waits_do_not_earn_a_refresh() {
        let program =
            compile("await sleep(0); await agent.consumed('1'); await agent.consumed('2')")
                .unwrap();
        let mut vm = Machine::new(&program);
        install(&mut vm, &[]).unwrap();
        let mut replay = Replay {
            checks: 4998,
            ..Replay::default()
        };
        for (id, elapsed, response) in [
            (0, 2_000_000_000, Response::Slept { ms: 0 }),
            (1, 700_000_000, Response::Reply(Reply::Changed(true))),
            (2, 700_000_000, Response::Reply(Reply::Changed(true))),
        ] {
            let mut host = Bindings {
                entries: &[],
                replay: &mut replay,
            };
            assert_eq!(vm.run(4096, &mut host), Status::Waiting);
            let result = deliver(
                &mut vm,
                &mut replay,
                &BTreeSet::new(),
                elapsed,
                id,
                response,
            );
            if id == 2 {
                assert_eq!(result.unwrap_err(), TOO_LONG);
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn rejects_legacy_and_corrupt_checkpoints() {
        assert!(Replay::decode(br#"{"detach_at":null,"steps":["Tool"]}"#).is_err());
        let mut bytes = Replay::default().encode();
        bytes.pop();
        assert!(Replay::decode(&bytes).is_err());
    }
}
