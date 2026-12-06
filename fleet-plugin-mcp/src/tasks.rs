//! Follows the tasks that the server runs tool calls as.

use crate::{
    calling::{self, MAX_SIZE, Output},
    client::{Call, Client, Error, Timer},
    rpc::{self, Reply, ResultType, RpcError},
};
use core::time::Duration;
use fleet_models::{Credentials, Http};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The wait between polls when the server suggests none.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// The shortest wait between polls.
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// The longest wait between polls.
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(300);

/// A task the server started for a tool call.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    /// The ID the server gave the task.
    #[serde(rename = "taskId")]
    pub id: String,
    /// The server's description of the task's state.
    pub status_message: Option<String>,
    /// How long the server suggests waiting between polls, in milliseconds.
    pub poll_interval_ms: Option<u64>,
}

/// The state of a task, as `tasks/get` returns it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    task_id: String,
    status: Status,
    status_message: Option<String>,
    poll_interval_ms: Option<u64>,
    result: Option<Map<String, Value>>,
    error: Option<RpcError>,
    input_requests: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Working,
    InputRequired,
    Completed,
    Failed,
    Cancelled,
}

impl<H, C, T> Client<H, C, T>
where
    H: Http + Sync,
    C: Credentials + Sync,
    T: Timer + Sync,
{
    /// Polls a task until it ends, after first waiting for `delay`, and returns the call's output.
    ///
    /// A task that needs input is cancelled, since Fleet cannot give it. A task the server no
    /// longer knows ends with an error output.
    pub async fn finish_task(&self, id: &str, delay: Duration) -> Result<Output, Error> {
        let mut delay = delay;
        loop {
            self.sleep(delay).await;
            let result = match self.task_request("tasks/get", id).await? {
                Reply::Result(result) => result,
                Reply::Error(error) if error.code == rpc::INVALID_PARAMS => {
                    return Ok(Output::error(format!(
                        "The MCP server no longer knows task {id}: {}\n\nThe task's effects may have occurred, but its result is lost.",
                        error.message
                    )));
                }
                Reply::Error(error) => return Err(Error::protocol(error)),
            };
            if rpc::result_type(&result).map_err(Error::Malformed)? != ResultType::Complete {
                return Err(Error::Malformed(
                    "the task state is not a complete result".into(),
                ));
            }
            let state = serde_json::from_value::<State>(Value::Object(result))
                .map_err(|error| Error::Malformed(format!("the task state is invalid: {error}")))?;
            if state.task_id != id {
                return Err(Error::Malformed(format!(
                    "the state of task {id} names task {}",
                    state.task_id
                )));
            }
            let mut text = match state.status {
                Status::Working => {
                    delay = poll_interval(state.poll_interval_ms);
                    continue;
                }
                Status::Completed => {
                    let result = state.result.ok_or_else(|| {
                        Error::Malformed("the completed task has no result".into())
                    })?;
                    return calling::complete(result);
                }
                Status::Failed => {
                    let error = state
                        .error
                        .ok_or_else(|| Error::Malformed("the failed task has no error".into()))?;
                    failed(id, error)
                }
                Status::Cancelled => format!("Task {id} was cancelled on the MCP server."),
                Status::InputRequired => {
                    let text = calling::input_required(state.input_requests.as_ref());
                    format!("{text} {}", self.abandon_task(id).await)
                }
            };
            if let Some(message) = state.status_message {
                text.push_str("\n\n");
                text.push_str(&message);
            }
            return Ok(Output::error(text));
        }
    }

    /// Asks the server to cancel a task. A task it no longer knows needs no cancelling.
    pub async fn cancel_task(&self, id: &str) -> Result<(), Error> {
        match self.task_request("tasks/cancel", id).await? {
            Reply::Result(result) => {
                if rpc::result_type(&result).map_err(Error::Malformed)? == ResultType::Complete {
                    Ok(())
                } else {
                    Err(Error::Malformed(
                        "the cancellation is not a complete result".into(),
                    ))
                }
            }
            Reply::Error(error) if error.code == rpc::INVALID_PARAMS => Ok(()),
            Reply::Error(error) => Err(Error::protocol(error)),
        }
    }

    /// Cancels a task whose result the call will not report, and describes the outcome.
    pub async fn abandon_task(&self, id: &str) -> String {
        match self.cancel_task(id).await {
            Ok(()) => format!("Fleet asked the MCP server to cancel task {id}."),
            Err(error) => format!(
                "Fleet could not cancel task {id}: {}.",
                crate::error_chain(&error)
            ),
        }
    }

    async fn task_request(&self, method: &'static str, id: &str) -> Result<Reply, Error> {
        let mut params = Map::new();
        params.insert("taskId".into(), id.into());
        let call = Call {
            method,
            name: Some(id),
            params,
            headers: &[],
            limit: MAX_SIZE,
            tasks: true,
        };
        Ok(self.send(&call).await?.reply)
    }
}

impl Task {
    /// Returns how long to wait before polling the task.
    pub fn poll_interval(&self) -> Duration {
        poll_interval(self.poll_interval_ms)
    }
}

/// Returns the wait between polls, within bounds, from the server's suggestion.
fn poll_interval(milliseconds: Option<u64>) -> Duration {
    milliseconds.map_or(DEFAULT_POLL_INTERVAL, |milliseconds| {
        Duration::from_millis(milliseconds).clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL)
    })
}

/// Describes the JSON-RPC error a task failed with.
fn failed(id: &str, error: RpcError) -> String {
    let mut text = format!("Task {id} failed on the MCP server: {error}");
    if let Some(data) = error.data.filter(|data| !data.is_null()) {
        text.push_str("\n\nDetails: ");
        text.push_str(&data.to_string());
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        calling::Block,
        client::testing::{Script, error, result},
    };
    use futures_util::FutureExt as _;
    use serde_json::json;

    fn task(status: &str, fields: &Value) -> Value {
        let mut task = json!({
            "resultType": "complete",
            "taskId": "786f",
            "status": status,
            "createdAt": "2026-11-25T10:30:00Z",
            "lastUpdatedAt": "2026-11-25T10:40:00Z",
            "ttlMs": 3_600_000,
        });
        task.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        task
    }

    fn finish(script: &Script) -> Result<Output, Error> {
        script
            .client()
            .finish_task("786f", Duration::from_secs(3))
            .now_or_never()
            .unwrap()
    }

    /// Returns the method and `Mcp-Name` header of each request.
    fn requests(script: &Script) -> Vec<(String, String)> {
        script
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let header = |name| request.headers()[name].to_str().unwrap().to_owned();
                (header("mcp-method"), header("mcp-name"))
            })
            .collect()
    }

    #[test]
    fn tasks_are_polled_until_they_complete() {
        let script = Script::new([
            result(1, &task("working", &json!({ "pollIntervalMs": 2000 }))),
            result(2, &task("working", &json!({}))),
            result(
                3,
                &task(
                    "completed",
                    &json!({
                        "result": {
                            "content": [{ "type": "text", "text": "No such city" }],
                            "isError": true,
                        },
                    }),
                ),
            ),
        ]);

        let output = finish(&script).unwrap();

        assert_eq!(
            output,
            Output {
                content: vec![Block::Text("No such city".into())],
                structured_content: None,
                is_error: true,
            },
        );
        assert_eq!(
            *script.waits.lock().unwrap(),
            [
                Duration::from_secs(3),
                Duration::from_secs(2),
                Duration::from_secs(5)
            ],
        );
        assert_eq!(
            requests(&script),
            vec![("tasks/get".into(), "786f".into()); 3]
        );
        let body = &script.bodies()[0];
        assert_eq!(body["params"]["taskId"], "786f");
        assert_eq!(
            body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"],
            json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } }),
        );
    }

    #[test]
    fn tasks_that_end_without_a_result_are_error_outputs() {
        let failed = task(
            "failed",
            &json!({
                "statusMessage": "Tool execution failed",
                "error": { "code": -32603, "message": "API rate limit exceeded", "data": { "retry": false } },
            }),
        );
        let input = task(
            "input_required",
            &json!({
                "inputRequests": { "name": { "method": "elicitation/create", "params": {} } },
            }),
        );
        let cases = [
            (
                vec![result(1, &failed)],
                "Task 786f failed on the MCP server: API rate limit exceeded (-32603)\n\nDetails: {\"retry\":false}\n\nTool execution failed",
                vec!["tasks/get"],
            ),
            (
                vec![result(1, &task("cancelled", &json!({})))],
                "Task 786f was cancelled on the MCP server.",
                vec!["tasks/get"],
            ),
            (
                vec![error(400, 1, -32602, "Task has expired")],
                "The MCP server no longer knows task 786f: Task has expired\n\nThe task's effects may have occurred, but its result is lost.",
                vec!["tasks/get"],
            ),
            (
                vec![
                    result(1, &input),
                    result(2, &json!({ "resultType": "complete" })),
                ],
                "This tool asked for user input, which Fleet does not support yet. Try another approach. Fleet asked the MCP server to cancel task 786f.",
                vec!["tasks/get", "tasks/cancel"],
            ),
            (
                vec![result(1, &input), error(500, 2, -32603, "Unavailable")],
                "This tool asked for user input, which Fleet does not support yet. Try another approach. Fleet could not cancel task 786f: the server answered HTTP 500 Internal Server Error: Unavailable (-32603).",
                vec!["tasks/get", "tasks/cancel"],
            ),
        ];

        for (responses, text, methods) in cases {
            let script = Script::new(responses);

            let output = finish(&script).unwrap();

            assert_eq!(output, Output::error(text));
            let sent = requests(&script)
                .into_iter()
                .map(|(method, name)| {
                    assert_eq!(name, "786f");
                    method
                })
                .collect::<Vec<_>>();
            assert_eq!(sent, methods);
        }
    }

    #[test]
    fn invalid_task_states_are_errors() {
        let cases = [
            (
                result(1, &task("paused", &json!({}))),
                false,
                "the server sent an invalid response: the task state is invalid: unknown variant `paused`, expected one of `working`, `input_required`, `completed`, `failed`, `cancelled`",
            ),
            (
                result(1, &task("completed", &json!({}))),
                false,
                "the server sent an invalid response: the completed task has no result",
            ),
            (
                result(1, &task("working", &json!({ "resultType": "task" }))),
                false,
                "the server sent an invalid response: the task state is not a complete result",
            ),
            (
                result(1, &task("working", &json!({ "taskId": "other" }))),
                false,
                "the server sent an invalid response: the state of task 786f names task other",
            ),
            (
                error(400, 1, -32601, "Method not found"),
                true,
                "the server does not support MCP 2026-07-28 at this URL: Method not found (-32601)",
            ),
        ];

        for (response, rejection, message) in cases {
            let error = finish(&Script::new([response])).unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(error.is_rejection(), rejection, "{message}");
        }
    }

    #[test]
    fn cancelling_needs_an_acknowledgement_unless_the_task_is_unknown() {
        let cancel = |response| {
            Script::new([response])
                .client()
                .cancel_task("786f")
                .now_or_never()
                .unwrap()
        };

        cancel(result(1, &json!({ "resultType": "complete" }))).unwrap();
        cancel(result(1, &json!({}))).unwrap();
        cancel(error(400, 1, -32602, "Task not found")).unwrap();
        let failed = cancel(error(400, 1, -32603, "Internal error")).unwrap_err();
        let task =
            cancel(result(1, &json!({ "resultType": "task", "taskId": "new" }))).unwrap_err();

        assert_eq!(
            failed.to_string(),
            "the server answered with an error: Internal error (-32603)"
        );
        assert_eq!(
            task.to_string(),
            "the server sent an invalid response: the cancellation is not a complete result"
        );
    }

    #[test]
    fn poll_intervals_follow_the_server_within_bounds() {
        let cases = [
            (None, Duration::from_secs(5)),
            (Some(0), Duration::from_secs(1)),
            (Some(2500), Duration::from_millis(2500)),
            (Some(86_400_000), Duration::from_secs(300)),
        ];

        for (milliseconds, interval) in cases {
            assert_eq!(poll_interval(milliseconds), interval);
        }
    }
}
