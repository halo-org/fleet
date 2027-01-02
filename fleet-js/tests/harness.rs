//! Compare where to host a worker operation using the actual fleet-js interpreter
//! but fake external operations. Run: `cargo test -p fleet-js --test harness`.
#![expect(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    reason = "bounded test fixtures, invalid responses must fail the probe"
)]
use fleet_js::{Call, Host, Machine, Program, Status};
use serde_json::{Value, json};
use std::collections::BTreeSet;

struct Stub;
impl Host for Stub {
    fn call(&mut self, _: &str, args: Vec<Option<String>>) -> Call {
        Call::Pending(
            args.first()
                .cloned()
                .flatten()
                .unwrap_or_else(|| "null".to_owned()),
        )
    }
}

fn item(id: &str) -> String {
    format!("item-{id}")
}

// A different, isolated execution per worker. Only a frozen lookup is bound.
fn bound(script: &Program, id: &str) -> String {
    let mut handler = Machine::new(script);
    handler.bind(&["own"], "own").unwrap();
    assert_eq!(handler.run(4096, &mut Stub), Status::Waiting);
    let call = handler.pending().next().unwrap().id;
    handler
        .resolve(call, Ok(Some(&json!(item(id)).to_string())))
        .unwrap();
    match handler.run(4096, &mut Stub) {
        Status::Complete(Some(s)) => serde_json::from_str(&s).unwrap(),
        status => panic!("{status:?}"),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "keep stub host dispatch and simulated admission together"
)]
fn exercise(mode: &str, n: usize, window: usize, restore: bool) -> bool {
    let script = include_str!("workflow.js");
    let program = Program::compile(&format!(
        "const mode='{mode}',n={n},window={window};{script}"
    ))
    .unwrap();
    let isolated = Program::compile("return await own();").unwrap();
    let mut vm = Machine::new(&program);
    for name in [
        "tools.message_agent",
        "tools.spawn_agent",
        "tools.stop_agent",
        "tools.lookup",
        "agent.send",
        "host.receive",
        "host.reply",
    ] {
        vm.bind(&name.split('.').collect::<Vec<_>>(), name).unwrap();
    }
    let mut responses = BTreeSet::new();
    let mut turns = 0;
    let mut events = 0;
    let mut reviews = 0;
    let mut sent = 0;
    let mut snapshots = 0;
    loop {
        match vm.run(4096, &mut Stub) {
            Status::Yielded => continue,
            Status::Failed(err) => panic!("{err}"),
            Status::Complete(Some(value)) => {
                let expected: BTreeSet<_> = (0..n).map(|i| item(&format!("w{i}"))).collect();
                let got: Vec<String> = serde_json::from_str(&value).unwrap();
                assert_eq!(got.len(), n);
                assert_eq!(got.into_iter().collect::<BTreeSet<_>>(), expected);
                assert_eq!(reviews, n.div_ceil(8));
                assert_eq!(sent, 1);
                println!(
                    "{mode:8} n={n} window={window} complete; worker turns={turns}, reviews={reviews}, restore points={snapshots}"
                );
                return true;
            }
            Status::Complete(None) => panic!("missing result"),
            Status::Waiting => (),
        }
        if restore {
            vm = Machine::restore(&program, &vm.snapshot().unwrap()).unwrap();
            snapshots += 1;
        }
        // Mimic Code Mode's first-64 admission rule, not its actual WASM host.
        let live: Vec<_> = vm
            .pending()
            .take(64)
            .map(|p| {
                (
                    p.id,
                    p.name.clone(),
                    serde_json::from_str::<Value>(&p.input).unwrap(),
                )
            })
            .collect();
        let mut next = None;
        for (id, name, args) in &live {
            let text = |key: &str| args[key].as_str().unwrap();
            let value = match name.as_str() {
                "tools.spawn_agent" => json!({"id":args["task"],"task":args["task"]}),
                "tools.stop_agent" => json!(true),
                "agent.send" => {
                    sent += 1;
                    json!("receipt")
                }
                "tools.lookup" => json!(item(text("key"))),
                "host.receive" => {
                    let Some((_, _, pending)) = live.iter().find(|(_, kind, call)| {
                        kind == "tools.message_agent"
                            && call["agent"].as_str().unwrap().starts_with('w')
                            && !responses.contains(call["agent"].as_str().unwrap())
                    }) else {
                        continue;
                    };
                    json!({"caller":pending["agent"]})
                }
                "host.reply" => {
                    assert_eq!(text("data"), item(text("caller")));
                    assert!(responses.insert(text("caller").to_owned()));
                    json!(true)
                }
                "tools.message_agent" => {
                    let who = text("agent");
                    let prompt: Value = serde_json::from_str(text("prompt")).unwrap();
                    if prompt.get("review").is_some() {
                        reviews += 1;
                        json!(json!({"ok":true}).to_string())
                    } else if mode == "turn" && prompt.get("write").is_some() {
                        turns += 1;
                        json!(json!({"request":"lookup"}).to_string())
                    } else {
                        let data = match mode {
                            "callback" if !responses.contains(who) => continue,
                            "callback" => item(who),
                            "turn" => prompt.get("data").unwrap().as_str().unwrap().to_owned(),
                            "bound" => bound(&isolated, who),
                            _ => unreachable!(),
                        };
                        assert_eq!(data, item(who));
                        turns += 1;
                        json!(
                            json!({"text":data,"review":who.strip_prefix('w').unwrap().parse::<usize>().unwrap()%8==0})
                                .to_string()
                        )
                    }
                }
                _ => unreachable!(),
            };
            next = Some((*id, value));
            break;
        }
        let Some((id, value)) = next else {
            println!(
                "{mode:8} n={n} window={window} stuck; {} admitted, next: {}",
                live.len(),
                vm.pending().nth(64).unwrap().name
            );
            return false;
        };
        vm.resolve(id, Ok(Some(&value.to_string()))).unwrap();
        events += 1;
        assert!(events < 10000);
        if restore {
            vm = Machine::restore(&program, &vm.snapshot().unwrap()).unwrap();
            snapshots += 1;
        }
    }
}

#[test]
fn compare_workflows() {
    for mode in ["turn", "bound", "callback"] {
        assert!(exercise(mode, 8, 8, true));
        assert_eq!(exercise(mode, 64, 64, false), mode != "callback");
        assert!(exercise(mode, 64, 16, false));
    }
}
