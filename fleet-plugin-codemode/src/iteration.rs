use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::collections::BTreeMap;

/// What a loop does with a message while its last message is still pending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Queue {
    /// Sends a new message.
    #[default]
    Each,
    /// Replaces the content of the pending message.
    Replace,
    /// Extends the content of the pending message.
    Append,
}

/// A message a loop sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    /// The ID of the message.
    pub id: u128,
    /// The text of the message, kept only to extend it.
    pub text: Option<String>,
}

/// What a loop keeps between iterations.
#[derive(Debug, Serialize, Deserialize)]
pub struct Progress {
    /// The number of the current iteration, from 0.
    pub iteration: u64,
    /// The state the iteration receives, as JSON.
    pub state: Box<RawValue>,
    /// When the iteration is due in Unix milliseconds, or none if it is due at once.
    pub due: Option<u64>,
    /// When the iteration started in Unix milliseconds, once it has.
    pub now: Option<u64>,
    /// The message the iteration sends, once it has returned one.
    pub outbox: Option<String>,
    /// The last message, kept while the queue may change it.
    pub message: Option<Sent>,
}

/// How an iteration starts.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    /// The iteration is not due until a time.
    Waiting(u64),
    /// The iteration started at a time, which must be kept before it runs.
    Started(u64),
    /// The iteration started at a time in an earlier attempt.
    Resumed(u64),
}

/// What an iteration returned.
#[derive(Debug)]
pub struct Step {
    /// Text to send to the agent.
    pub message: Option<String>,
    /// What happens after the iteration.
    pub then: Then,
}

/// What happens after an iteration.
#[derive(Debug)]
pub enum Then {
    /// The next iteration runs at a time, with new state if there is any.
    Next(u64, Option<Box<RawValue>>),
    /// The loop ends with the JSON of `done` as its output.
    Done(Box<RawValue>),
}

impl Queue {
    /// Returns the last message and its new text for a new message, if the queue changes it.
    ///
    /// The change applies only while the last message is pending.
    pub fn change(self, last: Option<&Sent>, text: &str) -> Option<(u128, String)> {
        let last = last?;
        let text = match self {
            Self::Each => return None,
            Self::Replace => text.into(),
            Self::Append => format!("{}\n\n{text}", last.text.as_deref().unwrap_or_default()),
        };
        Some((last.id, text))
    }

    /// Returns what the queue keeps of a message with its text to change it later.
    pub fn keep(self, id: u128, text: String) -> Option<Sent> {
        match self {
            Self::Each => None,
            Self::Replace => Some(Sent { id, text: None }),
            Self::Append => Some(Sent {
                id,
                text: Some(text),
            }),
        }
    }
}

impl Progress {
    /// Returns the progress of a loop before its first iteration, with its initial state.
    pub fn new(state: Option<Box<RawValue>>) -> Self {
        Self {
            iteration: 0,
            state: state.unwrap_or_else(|| RawValue::NULL.to_owned()),
            due: None,
            now: None,
            outbox: None,
            message: None,
        }
    }

    /// Starts the iteration at the current time unless it started earlier or is not due.
    pub fn start(&mut self, clock: u64) -> Start {
        if let Some(now) = self.now {
            return Start::Resumed(now);
        }
        if let Some(due) = self.due.filter(|due| clock < *due) {
            return Start::Waiting(due);
        }
        self.now = Some(clock);
        Start::Started(clock)
    }

    /// Decides the iteration's message, unless an earlier attempt decided one, and returns whether
    /// the progress changed.
    pub fn decide(&mut self, message: Option<String>) -> bool {
        if self.outbox.is_some() || message.is_none() {
            return false;
        }
        self.outbox = message;
        true
    }

    /// Moves to the next iteration, due at a time, keeping the state unless there is new state.
    pub fn advance(&mut self, due: u64, state: Option<Box<RawValue>>) {
        self.iteration = self.iteration.saturating_add(1);
        if let Some(state) = state {
            self.state = state;
        }
        self.due = Some(due);
        self.now = None;
        self.outbox = None;
    }

    /// Returns the key of an operation of the current iteration.
    pub fn key(&self, operation: &str) -> String {
        format!("{operation} {}", self.iteration)
    }

    /// Returns the prefix of the keys of the current iteration's tool calls.
    pub fn calls(&self) -> String {
        format!("{}.", self.iteration)
    }
}

impl Step {
    /// Reads the JSON of the value an iteration returned, or none for a value without JSON.
    pub fn parse(json: Option<&str>) -> Result<Self, String> {
        let invalid = || {
            let returned = match json.map(serde_json::from_str::<Value>) {
                Some(Ok(Value::Null)) => "null",
                Some(Ok(Value::Bool(_))) => "a boolean",
                Some(Ok(Value::Number(_))) => "a number",
                Some(Ok(Value::String(_))) => "a string",
                Some(Ok(Value::Array(_))) => "an array",
                Some(Ok(Value::Object(_)) | Err(_)) | None => "undefined",
            };
            format!("An iteration must return an object with `next` or `done`, not {returned}.")
        };
        let fields = json
            .and_then(|json| serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(json).ok())
            .ok_or_else(invalid)?;
        let (mut state, mut next, mut message, mut done) = (None, None, None, None);
        for (name, value) in fields {
            match name.as_str() {
                "state" => state = Some(value),
                "next" => {
                    next = serde_json::from_str(value.get()).map_err(|_| {
                        "`next` must be a time in Unix milliseconds, as a whole number.".to_owned()
                    })?;
                }
                "message" => {
                    message = serde_json::from_str(value.get())
                        .map_err(|_| "`message` must be a string.".to_owned())?;
                }
                "done" => done = Some(value),
                name => {
                    return Err(format!(
                        "An iteration returns `state`, `next`, `message` and `done`, not `{name}`."
                    ));
                }
            }
        }
        let then = match (done, next) {
            (Some(done), _) => Then::Done(done),
            (None, Some(next)) => Then::Next(next, state),
            (None, None) => return Err("An iteration must return `next` unless it is done.".into()),
        };
        Ok(Self { message, then })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;

    const ID: u128 = u128::MAX - 1;

    fn parse(json: &str) -> Step {
        Step::parse(Some(json)).unwrap()
    }

    fn sent(text: &str) -> Sent {
        Sent {
            id: ID,
            text: Some(text.into()),
        }
    }

    /// Stores and loads progress as a retried execution would.
    fn reload(progress: &Progress) -> Progress {
        serde_json::from_slice(&serde_json::to_vec(progress).unwrap()).unwrap()
    }

    #[test]
    fn iterations_return_the_next_time_state_and_message() {
        let step = parse(r#"{"next":60000,"state":{"b":1,"a":[2]},"message":"Hi"}"#);
        let kept = parse(r#"{"next":0,"message":null}"#);
        let cleared = parse(r#"{"next":0,"state":null}"#);

        assert_eq!(step.message.as_deref(), Some("Hi"));
        let Then::Next(next, Some(state)) = step.then else {
            panic!("expected the next iteration: {step:?}")
        };
        assert_eq!((next, state.get()), (60_000, r#"{"b":1,"a":[2]}"#));
        assert_matches!(
            kept,
            Step {
                message: None,
                then: Then::Next(0, None)
            }
        );
        assert_matches!(cleared.then, Then::Next(0, Some(state)) if state.get() == "null");
    }

    #[test]
    fn iterations_end_when_they_return_done() {
        let ended = parse(r#"{"done":0,"next":5,"message":"Bye"}"#);

        assert_matches!(parse(r#"{"done":null}"#).then, Then::Done(done) if done.get() == "null");
        assert_matches!(ended.then, Then::Done(done) if done.get() == "0");
        assert_eq!(ended.message.as_deref(), Some("Bye"));
    }

    #[test]
    fn invalid_iteration_results_are_explained() {
        let error = |json| Step::parse(json).unwrap_err();

        assert_eq!(
            error(None),
            "An iteration must return an object with `next` or `done`, not undefined."
        );
        assert_eq!(
            error(Some("[1]")),
            "An iteration must return an object with `next` or `done`, not an array."
        );
        assert_eq!(
            error(Some(r#"{"state":1}"#)),
            "An iteration must return `next` unless it is done."
        );
        assert_eq!(
            error(Some(r#"{"next":1.5}"#)),
            "`next` must be a time in Unix milliseconds, as a whole number."
        );
        assert_eq!(
            error(Some(r#"{"next":1,"message":["Hi"]}"#)),
            "`message` must be a string."
        );
        assert_eq!(
            error(Some(r#"{"next":1,"nxt":2}"#)),
            "An iteration returns `state`, `next`, `message` and `done`, not `nxt`."
        );
    }

    #[test]
    fn queues_change_the_last_message_or_send_another() {
        let last = sent("Tick");

        assert_eq!(Queue::Each.change(Some(&last), "Tock"), None);
        assert_eq!(
            Queue::Replace.change(Some(&last), "Tock"),
            Some((ID, "Tock".into()))
        );
        assert_eq!(
            Queue::Append.change(Some(&last), "Tock"),
            Some((ID, "Tick\n\nTock".into()))
        );
        assert_eq!(Queue::Append.change(None, "Tock"), None);
        assert_eq!(Queue::Each.keep(ID, "Tick".into()), None);
        assert_eq!(
            Queue::Replace.keep(ID, "Tick".into()),
            Some(Sent { id: ID, text: None })
        );
        assert_eq!(Queue::Append.keep(ID, "Tick".into()), Some(last));
    }

    #[test]
    fn retried_iterations_keep_their_time_keys_and_message() {
        let mut progress = Progress::new(None);

        let started = progress.start(100);
        let mut retried = reload(&progress);
        let decided = retried.decide(Some("Tick".into()));
        let mut decided_again = reload(&retried);

        assert_eq!(started, Start::Started(100));
        assert_eq!(retried.start(250), Start::Resumed(100));
        assert_eq!(
            (retried.state.get(), retried.key("send"), retried.calls()),
            ("null", "send 0".into(), "0.".into())
        );
        assert!(decided);
        assert!(!decided_again.decide(None));
        assert!(!decided_again.decide(Some("Tock".into())));
        assert_eq!(decided_again.outbox.as_deref(), Some("Tick"));
    }

    #[test]
    fn iterations_after_the_first_wait_until_they_are_due() {
        let state = RawValue::from_string("[1]".into()).unwrap();
        let mut progress = Progress::new(Some(state));
        progress.start(100);
        progress.decide(Some("Tick".into()));
        progress.message = Some(sent("Tick"));

        progress.advance(200, None);
        let mut retried = reload(&progress);

        assert_eq!(retried.start(150), Start::Waiting(200));
        assert_eq!(retried.start(250), Start::Started(250));
        assert_eq!(retried.start(300), Start::Resumed(250));
        assert_eq!(
            (retried.state.get(), retried.key("edit"), retried.calls()),
            ("[1]", "edit 1".into(), "1.".into())
        );
        assert_eq!(
            (retried.outbox, retried.message),
            (None, Some(sent("Tick")))
        );
    }
}
