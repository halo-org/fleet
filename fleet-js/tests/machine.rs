//! Language semantics, resource limits and resumability.
#![expect(
    clippy::literal_string_with_formatting_args,
    reason = "JavaScript literals"
)]
use fleet_js::{Call, Host, Machine, Program, Status};
use serde_json::{Value, json};

struct Requests;
impl Host for Requests {
    fn call(&mut self, _: &str, args: Vec<Option<String>>) -> Call {
        Call::Pending(args.into_iter().next().flatten().unwrap_or_default())
    }
}

fn finish(vm: &mut Machine<'_>) -> Status {
    loop {
        let status = vm.run(1000, &mut Requests);
        if status != Status::Yielded {
            return status;
        }
    }
}

#[expect(clippy::unwrap_used, reason = "test helper")]
fn execute(source: &str) -> Status {
    let program = Program::compile(source).unwrap();
    finish(&mut Machine::new(&program))
}

#[expect(clippy::unwrap_used, reason = "test helper")]
fn eval(source: &str) -> Value {
    let result = execute(source);
    let Status::Complete(Some(text)) = result else {
        panic!("{result:?}")
    };
    let value: Value = serde_json::from_str(&text).unwrap();
    if std::env::var_os("FLEET_JS_COMPARE_NODE").is_some() {
        let body = format!(
            "(async () => {{ 'use strict'; {source}\n}})().then(x => console.log(JSON.stringify(x)))"
        );
        let output = std::process::Command::new("node")
            .args(["-e", &body])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reference: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value, reference);
    }
    value
}

#[test]
fn functions_and_patterns() {
    let result = eval(
        r"
        const f = (x, y = 2, ...rest) => x ** y + rest.length;
        const {a: [x, ...tail], b = 'b', ...other} = {a:[3,4,5], c:true};
        const fs = [];
        for(let i=0;i<3;i++) fs.push(() => i);
        let chunk; ({chunk} = {chunk:7});
        return [f(x, undefined, ...tail), other, b, fs.map(fn=>fn()), chunk, fact(6)];
        function fact(n) { return n ? n * fact(n-1) : 1; }
    ",
    );
    assert_eq!(result, json!([11,{"c":true},"b",[0,1,2],7,720]));
}

#[test]
fn parameter_defaults_cannot_see_body_declarations() {
    let result = eval(
        r"
        const target = 'outer';
        function f(get = () => target) {
            const target = 'inner';
            return get();
        }
        function g({read = () => [target, x]} = {}, x = 1) {
            const before = target;
            if (true) { var target = 'body'; }
            var x;
            return [before, ++x, read(), local()];
            function local() { return target; }
        }
        return [f(), g()];
    ",
    );
    assert_eq!(result, json!(["outer", [null, 2, ["outer", 1], "body"]]));
    assert!(Program::compile("function f(x = 1) { let x; }").is_err());
}

#[test]
fn properties_and_chains() {
    let result = eval(
        r"
        let n = 0;
        const o = {a:1, inc(x) { this.a += x; return this.a; }};
        o.b ??= 7; o.a ||= 42;
        const first = o?.inc?.(3);
        delete o.b;
        const missing = o.none?.[n++].x ?? o.a++;
        return [first,missing,n,`n=${n} ${`ok:${o.a}`}`,Object.keys(o),typeof absent];
    ",
    );
    assert_eq!(
        result,
        json!([4, 4, 0, "n=0 ok:5", ["a", "inc"], "undefined"])
    );
}

#[test]
fn callbacks_and_collections() {
    let result = eval(
        r"
        const values = Array.from({length:5}, (_,i)=>i);
        const doubles = values.filter(x=>x%2).flatMap(x=>[x,x]).sort((a,b)=>b-a);
        const m = new Map([['a',1],['b',2]]); m.set('c',3);
        const s = new Set(doubles); s.add(4);
        const keys = []; for (const [k,v] of m) keys.push(k+v);
        return [doubles, doubles.reduce((s,v)=>s+v,0), [...s], keys, Object.fromEntries(m)];
    ",
    );
    assert_eq!(
        result,
        json!([[3,3,1,1],8,[3,1,4],["a1","b2","c3"],{"a":1,"b":2,"c":3}])
    );
}

#[test]
fn finally_intercepts_returns_and_loop_control() {
    let result = eval(
        r"
        const out=[];
        async function f(i) {
            try { if (i) throw new Error('oops'); return 1; }
            catch (e) {return e.message;}
            finally {await 0; out.push('end');}
        }
        for (const i of [0,1,2,3]) {
            try { if (i===2) continue; if(i===3) break; out.push(await f(i)); }
            finally {out.push(i);}
        }
        switch(out[1]) {case 0: return null; case 1: out.push('one'); break; default: throw 0;}
        return out;
    ",
    );
    assert_eq!(result, json!(["end", 1, 0, "end", "oops", 1, 2, 3, "one"]));
}

#[test]
fn strings_and_numbers() {
    let result = eval(
        r"
        const words = '  Hi  there '.trim().toLowerCase().split(/\s+/);
        return [words.join('-'), /hi/i.test('HI'), 'a2b3'.match(/\d/g), 'x😄'.length,
                'abcd'.slice(-2), 'x'.repeat(3), (255).toString(16), Math.max(1,2), 8 >>> 1,
                JSON.stringify({z: undefined, n: NaN, a: [true,Infinity]}),new Date(0).toISOString()];
    ",
    );
    assert_eq!(
        result,
        json!([
            "hi-there",
            true,
            ["2", "3"],
            3,
            "cd",
            "xxx",
            "ff",
            2,
            4,
            "{\"n\":null,\"a\":[true,null]}",
            "1970-01-01T00:00:00.000Z"
        ])
    );
}

#[test]
fn scans_strings_by_code_unit() {
    let count = eval(
        "const s='a'.repeat(4096);let n=0;for(let i=0;i<s.length;i++){if(s[i]==='a')n++}return n",
    );
    assert_eq!(count, 4096);

    let result = eval(
        r"
        const s = 'é😄文a'.repeat(1024);
        let count = 0;
        for (let i = s.length - 1; i >= 0; i--) {
            if (s[i] === '文') count++;
        }
        return [count, s.length, s[0], s[1] === s[2], s[2].charCodeAt(0),
                s[5119], s[5120] === undefined, [...s].length];
    ",
    );
    assert_eq!(
        result,
        json!([1024, 5120, "é", false, 0xde04, "a", true, 4096])
    );
}

#[test]
fn restores_indexed_strings_and_surrogate_halves() {
    let program = Program::compile(
        r"
        const s = (await wait()).repeat(1024);
        const high = s[1];
        await wait();
        return [s.length, high === s[4093], high.length, s[4095], s.slice(1, 3)];
    ",
    )
    .unwrap();
    let mut vm = Machine::new(&program);
    vm.bind(&["wait"], "wait").unwrap();
    assert_eq!(finish(&mut vm), Status::Waiting);
    vm.resolve(0, Ok(Some(r#""é😄z""#))).unwrap();
    assert_eq!(finish(&mut vm), Status::Waiting);
    let bytes = vm.snapshot().unwrap();
    let mut vm = Machine::restore(&program, &bytes).unwrap();
    vm.resolve(1, Ok(None)).unwrap();
    assert_eq!(
        finish(&mut vm),
        Status::Complete(Some(r#"[4096,true,1,"z","😄"]"#.into()))
    );
    assert!(matches!(execute("return '😄'[0]"), Status::Failed(_)));
}

#[test]
fn supervisor_tracks_progress_in_completion_order() {
    let result = eval(
        r"
        const workers = ['editor', 'writer', 'reviewer'];
        const pending = new Map();
        const tasks = workers.map(task => new Promise(resolve => pending.set(task, resolve))
            .then(reason => ({task, reason})));
        const first = Promise.race(tasks);
        const all = Promise.all(tasks);
        pending.get('reviewer')('refused');
        const alert = await first;
        for (const [task, resolve] of pending) resolve('done');
        const finished = (await all).filter(({reason}) => reason === 'done');
        return [alert, finished.map(({task}) => task)];
    ",
    );
    assert_eq!(
        result,
        json!([{"task":"reviewer","reason":"refused"},["editor","writer"]])
    );
}

#[test]
fn retries_rejections_and_reports_partial_results() {
    let result = eval(
        r"
        const attempts = [];
        async function read(key, retry = false) {
            attempts.push(key);
            await 0;
            if (key !== 'a' || !retry) throw new Error(`missing ${key}`);
            return key;
        }
        const jobs = ['a','b'].map(key => read(key).catch(() => read(key, true))
            .catch(error => { throw error.message; }));
        const winner = await Promise.any(jobs);
        const report = await Promise.allSettled(jobs);
        const fallback = await Promise.all(jobs).catch(reason => `retry: ${reason}`);
        return [winner, attempts, report, fallback];
    ",
    );
    assert_eq!(
        result,
        json!([
            "a", ["a", "b", "a", "b"],
            [{"status":"fulfilled","value":"a"},{"status":"rejected","reason":"missing b"}],
            "retry: missing b"
        ])
    );
}

#[test]
fn promise_order_and_rejection() {
    let result = eval(
        r"
        let trace = [];
        const p = new Promise((resolve,reject) => {
            trace.push(1); resolve(Promise.resolve(4)); reject('late');
        });
        p.then(x=>trace.push(x));
        (async () => {trace.push(2); await 0; trace.push(3)})();
        await p.finally(()=>trace.push(5));
        const any = await Promise.any([Promise.reject('a'), 7]);
        const errors=await Promise.any([Promise.reject(3),Promise.reject(2)]).catch(e=>[e.name,e.errors]);
        return [trace,any,errors,await Promise.allSettled([1,Promise.reject('no')])];
    ",
    );
    assert_eq!(
        result,
        json!([[1,2,3,4,5],7,["AggregateError",[3,2]],[{"status":"fulfilled","value":1},{"status":"rejected","reason":"no"}]])
    );
}

#[test]
fn async_handler_jobs_precede_adoption() {
    let source = r"
        const {promise, resolve} = Promise.withResolvers();
        const outside = Promise.resolve().then(async () => {
            Promise.resolve().then(() => 0).then(() => resolve('inside'));
            return 'outside';
        });
        return await Promise.race([outside, promise]);
    ";
    assert_eq!(eval(source), "inside");

    let program = Program::compile(source).unwrap();
    let mut vm = Machine::new(&program);
    loop {
        let status = vm.run(1, &mut ());
        if status != Status::Yielded {
            assert_eq!(status, Status::Complete(Some(r#""inside""#.into())));
            break;
        }
        vm = Machine::restore(&program, &vm.snapshot().unwrap()).unwrap();
    }
}

#[test]
fn async_handler_adoption_starts_at_the_first_await() {
    let result = eval(
        r"
        const {promise, resolve} = Promise.withResolvers();
        const outside = Promise.resolve().then(async () => {
            await 0;
            await 0;
            Promise.resolve().then(() => 0).then(() => resolve('inside'));
            throw 'outside';
        });
        return Promise.race([outside, promise]).catch(reason => reason);
    ",
    );
    assert_eq!(result, "outside");
}

#[test]
fn restores_deeply_nested_loop_scopes() {
    let source = "for (const x of [0]) ".repeat(33) + "await wait(); return 42;";
    let program = Program::compile(&source).unwrap();
    let mut vm = Machine::new(&program);
    vm.bind(&["wait"], "wait").unwrap();
    assert_eq!(finish(&mut vm), Status::Waiting);
    let mut vm = Machine::restore(&program, &vm.snapshot().unwrap()).unwrap();
    vm.resolve(0, Ok(None)).unwrap();
    assert_eq!(finish(&mut vm), Status::Complete(Some("42".into())));
}

#[test]
fn callable_arguments_throw_before_calling_the_host() {
    let program = Program::compile(
        r"
        const errors = [];
        for (const fn of [() => 1, String, wait, Promise.withResolvers().resolve]) {
            try { wait(fn); } catch (e) { errors.push(e.name); }
        }
        return [errors, JSON.stringify(() => 1), JSON.stringify({fn: wait})];
    ",
    )
    .unwrap();
    let mut vm = Machine::new(&program);
    vm.bind(&["wait"], "wait").unwrap();
    let status = finish(&mut vm);
    assert!(vm.pending().next().is_none());
    assert_eq!(
        status,
        Status::Complete(Some(
            r#"[["TypeError","TypeError","TypeError","TypeError"],null,"{}"]"#.into()
        ))
    );
}

#[test]
fn snapshot_every_instruction_including_jobs() {
    let program=Program::compile(r"
        const shared = {xs:[]}; shared.self=shared;
        const add = x => shared.xs.push(x);
        const results=[1,2].map(async n=>{try{add(await wait(n));}catch(e){add(e.message);}finally{add(n);}});
        await Promise.all(results);
        return [shared===shared.self,shared.xs];
    ").unwrap();
    let mut vm = Machine::new(&program);
    vm.bind(&["wait"], "wait").unwrap();
    let mut count = 0;
    loop {
        let status = vm.run(1, &mut Requests);
        let bytes = vm.snapshot().unwrap();
        vm = Machine::restore(&program, &bytes).unwrap();
        match status {
            Status::Yielded => (),
            Status::Waiting => {
                if count == 0 {
                    vm.resolve(1, Err("refused")).unwrap();
                } else {
                    vm.resolve(0, Ok(Some("42"))).unwrap();
                }
                count += 1;
            }
            _ => {
                assert_eq!(
                    status,
                    Status::Complete(Some("[true,[\"refused\",2,42,1]]".into()))
                );
                break;
            }
        }
    }
}

#[test]
fn racing_keeps_the_loser_live() {
    let program = Program::compile(
        r"
        const log=[];
        const a=wait('a').then(v=>log.push(v));
        const b=wait('b').then(v=>log.push(v));
        await Promise.race([a,b]);
        await wait(log.join());
        return log;
    ",
    )
    .unwrap();
    let mut vm = Machine::new(&program);
    vm.bind(&["wait"], "wait").unwrap();
    assert_eq!(finish(&mut vm), Status::Waiting);
    vm.resolve(1, Ok(Some("7"))).unwrap();
    assert_eq!(finish(&mut vm), Status::Waiting);
    let ops = vm
        .pending()
        .map(|o| (o.id, o.input.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(ops, [(0, "\"a\""), (2, "\"7\"")]);
    let bytes = vm.snapshot().unwrap();
    let mut restored = Machine::restore(&program, &bytes).unwrap();
    restored.resolve(0, Ok(Some("8"))).unwrap();
    restored.resolve(2, Ok(None)).unwrap();
    assert_eq!(
        finish(&mut restored),
        Status::Complete(Some("[7,8]".into()))
    );
}

#[test]
fn idle_size_and_reclamation() {
    for code in [
        "return await wait()",
        "for(let i=0;;i++) { const unused = {i}; await wait(i); }",
    ] {
        let p = Program::compile(code).unwrap();
        let mut vm = Machine::new(&p);
        vm.bind(&["wait"], "wait").unwrap();
        assert_eq!(finish(&mut vm), Status::Waiting);
        let size = vm.snapshot().unwrap().len();
        println!("idle {size} bytes: {code}");
        assert!(size < 2048);
        if code.starts_with("for") {
            for i in 0..10000 {
                vm.resolve(i, Ok(None)).unwrap();
                assert_eq!(finish(&mut vm), Status::Waiting);
            }
            let after = vm.snapshot().unwrap().len();
            println!("after 10k: {after}");
            assert!(after < size + 256);
        }
    }
}

#[test]
fn refuses_corruption_wrong_code_and_unknown_ids() {
    let p = Program::compile("return 1").unwrap();
    let mut vm = Machine::new(&p);
    let mut bytes = vm.snapshot().unwrap();
    assert!(Machine::restore(&Program::compile("return 2").unwrap(), &bytes).is_err());
    bytes[0] ^= 1;
    assert!(Machine::restore(&p, &bytes).is_err());
    bytes[0] ^= 1;
    bytes[10] ^= 1;
    assert!(Machine::restore(&p, &bytes).is_err());
    assert!(vm.resolve(0, Ok(None)).is_err());
}

#[test]
fn limits_and_unsupported_features_fail_closed() {
    for source in [
        "return eval('1')",
        "class X {}",
        "function* g() {}",
        "import x from 'x'",
        "const a=1; const a=2;",
        &"!".repeat(5000),
    ] {
        assert!(Program::compile(source).is_err(), "{source}");
    }
    for source in [
        "return 'a'.repeat(1e10)",
        "return new Array(1e9)",
        "return new Array(65536).fill('a'.repeat(65536)).slice()",
        "const cycle=[];cycle.push(cycle);return String(cycle)",
        "return new Promise(()=>{})",
        "return Date.now()",
        "function f(){return f()} return f()",
        "const x={}; x.x=x; return x",
        "const a=1;a=2",
        "while(true){}",
    ] {
        assert!(matches!(execute(source), Status::Failed(_)), "{source}");
    }
}
