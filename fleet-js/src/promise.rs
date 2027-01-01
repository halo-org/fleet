//! Promise reactions resume a single suspended frame or run a handler as a new job.
use crate::{
    Completion, Destination, Fault, Host, Id, Job, Kind, Machine, Promise, Reaction, Settlement,
    Value, VmResult,
};

impl Machine<'_> {
    pub(super) fn promise(&self, id: Id) -> VmResult<&Promise> {
        if let Kind::Promise(p) = &self.node(id)?.kind {
            Ok(p)
        } else {
            Err(Fault::Invalid)
        }
    }

    fn promise_mut(&mut self, id: Id) -> VmResult<&mut Promise> {
        if let Kind::Promise(p) = &mut self.node_mut(id)?.kind {
            Ok(p)
        } else {
            Err(Fault::Invalid)
        }
    }

    pub(super) fn settled(&mut self, value: Settlement) -> VmResult<Value> {
        let p = self.alloc(Kind::Promise(Promise::default()))?;
        self.resolve_promise(p.id()?, value)?;
        Ok(p)
    }

    pub(super) fn resolve_promise(&mut self, id: Id, result: Settlement) -> VmResult<()> {
        let p = self.promise_mut(id)?;
        if p.locked {
            return Ok(());
        }
        p.locked = true;
        if let Ok(v) = &result
            && matches!(self.kind(v), Some(Kind::Promise(_)))
        {
            let from = v.id()?;
            if from == id {
                let e = self.error("TypeError", "Promise resolution cycle")?;
                return self.finish(id, Err(e));
            }
            self.reserve(128)?;
            self.state.jobs.push_back(Job::Adopt(from, id));
            return Ok(());
        }
        if let Ok(Value::Ref(obj)) = &result
            && self.field(*obj, "then")?.is_some_and(|v| self.callable(&v))
        {
            let e = self.error("TypeError", "Custom thenables are not supported")?;
            return self.finish(id, Err(e));
        }
        self.finish(id, result)
    }

    fn finish(&mut self, id: Id, result: Settlement) -> VmResult<()> {
        let p = self.promise_mut(id)?;
        if p.result.is_some() {
            return Err(Fault::Invalid);
        }
        let listeners = core::mem::take(&mut p.listeners);
        p.result = Some(result);
        self.charge(listeners.len())?;
        for reaction in listeners {
            let value = self.promise(id)?.result.clone().ok_or(Fault::Invalid)?;
            self.queue(reaction, value)?;
        }
        Ok(())
    }

    fn queue(&mut self, reaction: Reaction, result: Settlement) -> VmResult<()> {
        self.reserve(
            128 + match &result {
                Ok(v) | Err(v) => v.size(),
            },
        )?;
        self.state.jobs.push_back(Job::React(reaction, result));
        Ok(())
    }

    fn listen(&mut self, id: Id, reaction: Reaction) -> VmResult<()> {
        self.reserve(128)?;
        let p = self.promise_mut(id)?;
        if let Some(result) = p.result.clone() {
            self.queue(reaction, result)
        } else {
            p.listeners.push(reaction);
            Ok(())
        }
    }

    pub(super) fn suspend(&mut self, value: Value) -> VmResult<()> {
        let p = if matches!(self.kind(&value), Some(Kind::Promise(_))) {
            value
        } else {
            self.settled(Ok(value))?
        };
        let mut frame = self.state.frames.pop().ok_or(Fault::Invalid)?;
        if let Destination::AsyncHandler { promise, out } = frame.target {
            frame.target = Destination::Resolve(promise);
            self.listen(p.id()?, Reaction::Await(Box::new(frame)))?;
            return self.resolve_promise(out, Ok(Value::Ref(promise)));
        }
        self.listen(p.id()?, Reaction::Await(Box::new(frame)))
    }

    pub(super) fn then(&mut self, this: &Value, ok: Value, err: Value) -> VmResult<Value> {
        if !matches!(self.kind(this), Some(Kind::Promise(_))) {
            return Err(Fault::type_error("expected a promise"));
        }
        let out = self.alloc(Kind::Promise(Promise::default()))?;
        self.listen(
            this.id()?,
            Reaction::Then {
                ok,
                err,
                out: out.id()?,
            },
        )?;
        Ok(out)
    }

    pub(super) fn job(&mut self, job: Job, host: &mut impl Host) -> VmResult<()> {
        match job {
            Job::Adopt(from, to) => self.listen(from, Reaction::Forward(to)),
            Job::React(Reaction::Forward(to), result) => self.finish(to, result),
            Job::React(Reaction::Await(mut frame), result) => match result {
                Ok(value) => {
                    frame.stack.push(value);
                    self.state.frames.push(*frame);
                    Ok(())
                }
                Err(reason) => {
                    self.state.frames.push(*frame);
                    self.unwind(Completion::Throw(reason))
                }
            },
            Job::React(Reaction::Then { ok, err, out }, result) => {
                let callback = if result.is_ok() { ok } else { err };
                if !self.callable(&callback) {
                    return self.resolve_promise(out, result);
                }
                let arg = result.unwrap_or_else(core::convert::identity);
                if let Err(e) = self.invoke(
                    callback,
                    Value::Undefined,
                    vec![arg],
                    false,
                    Destination::Resolve(out),
                    host,
                ) {
                    let reason = self.exception(e)?;
                    self.resolve_promise(out, Err(reason))?;
                }
                Ok(())
            }
        }
    }
}
