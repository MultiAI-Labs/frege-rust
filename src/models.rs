//! The shapes Frege returns.

use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::error::{Error, Result};

/// One tool generated from the project's active OpenAPI spec.
///
/// [`input_schema`](Self::input_schema) is the JSON Schema its arguments are
/// keyed by, which is what a UI renders and an agent reads.
///
/// Every field except [`tool_name`](Self::tool_name) defaults, so a field the
/// server stops sending — or renames — costs you that one value rather than the
/// whole response. `tool_name` is the exception on purpose: an `Operation` you
/// cannot call is not worth handing back.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Operation {
    /// Stable id of the operation within the spec.
    #[serde(default)]
    pub id: String,
    /// The name to pass to [`Client::invoke`](crate::Client::invoke).
    pub tool_name: String,
    /// The upstream HTTP method this tool performs.
    #[serde(default)]
    pub method: String,
    /// The upstream path this tool calls.
    #[serde(default)]
    pub path: String,
    /// One-line summary from the spec.
    #[serde(default)]
    pub summary: String,
    /// Long description from the spec.
    #[serde(default)]
    pub description: String,
    /// The spec's tags for this operation.
    #[serde(default)]
    pub tags: Vec<String>,
    /// JSON Schema for the tool's arguments.
    #[serde(default)]
    pub input_schema: Map<String, Value>,
}

/// What the upstream API answered when Frege ran a tool.
///
/// Note the two statuses in play. Getting a `ToolResult` at all means *Frege*
/// accepted the call; [`status_code`](Self::status_code) is what the third-party
/// API then said. A 200 from Frege routinely carries a 403 from upstream, and
/// flattening the two would hide which side refused.
///
/// `Debug` deliberately prints neither the body nor the query string of the
/// upstream URL: this is a customer's data, and a `ToolResult` reaches a log
/// through `tracing::error!(?err)` or an `unwrap` far more often than anyone
/// intends. Read [`body`](Self::body) when you want it.
#[derive(Clone, Serialize)]
#[non_exhaustive]
pub struct ToolResult {
    /// The tool that ran.
    pub tool_name: String,
    /// HTTP method used against the upstream.
    pub method: String,
    /// Full upstream URL that was called.
    pub url: String,
    /// The **upstream's** HTTP status, not Frege's.
    pub status_code: u16,
    /// The upstream's response body, exactly as it arrived.
    pub body: String,
    // Parsed on demand by `json()` and cached here, so a result the caller only
    // ever reads as text — or deserializes straight into a type of their own —
    // never pays for a second copy of a large body.
    #[serde(skip)]
    json: OnceLock<Option<Value>>,
}

impl ToolResult {
    /// Whether the upstream answered 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status_code)
    }

    /// [`body`](Self::body) parsed, when it parses as JSON.
    ///
    /// Frege returns the upstream body as a JSON *string* rather than an
    /// embedded object, because an upstream is free to answer with CSV, XML or
    /// nothing at all. So `None` means "that body was not JSON", never "the call
    /// failed".
    ///
    /// Parsed on first use and cached: a caller who only reads
    /// [`body`](Self::body) never pays for it.
    pub fn json(&self) -> Option<&Value> {
        self.json
            .get_or_init(|| serde_json::from_str(&self.body).ok())
            .as_ref()
    }

    /// Turn a non-2xx **upstream** response into an [`Error::Upstream`].
    ///
    /// Frege's own failures already arrive as [`Error::Api`]; this is the opt-in
    /// for treating the third party's refusal the same way.
    pub fn error_for_upstream_status(self) -> Result<Self> {
        if self.is_success() {
            Ok(self)
        } else {
            Err(Error::Upstream(Box::new(self)))
        }
    }

    /// Deserialize the upstream body into a type of your own.
    pub fn json_as<T: DeserializeOwned>(&self) -> Result<T> {
        // Reuse the parsed value when `json()` has already built one, and parse
        // the text directly when it has not. Either way the body is walked once.
        match self.json.get() {
            Some(Some(value)) => T::deserialize(value).map_err(Error::Decode),
            _ => serde_json::from_str(&self.body).map_err(Error::Decode),
        }
    }
}

// Hand-written: see the type's own documentation. The body is the customer's
// data and the URL's query string is where a credential ends up when the
// upstream takes one there.
impl fmt::Debug for ToolResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolResult")
            .field("tool_name", &self.tool_name)
            .field("method", &self.method)
            .field("url", &redact_query(&self.url))
            .field("status_code", &self.status_code)
            .field(
                "body",
                &format_args!("<{} bytes, redacted>", self.body.len()),
            )
            .finish()
    }
}

/// `https://api.example/v1/orders?token=…` printed without the `?…`.
fn redact_query(url: &str) -> String {
    match url.split_once(['?', '#']) {
        Some((head, _)) => format!("{head}?<redacted>"),
        None => url.to_owned(),
    }
}

impl<'de> Deserialize<'de> for ToolResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        // Every field is read leniently. `#[serde(default)]` alone covers a
        // *missing* key, but a Go backend writes `null` for an absent pointer or
        // an empty `any`, and a 204 upstream produces exactly that. Refusing the
        // whole response over it would throw away the `status_code` that did
        // arrive — the opposite of what this type exists for.
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default, deserialize_with = "lenient_string")]
            tool_name: String,
            #[serde(default, deserialize_with = "lenient_string")]
            method: String,
            #[serde(default, deserialize_with = "lenient_string")]
            url: String,
            #[serde(default, deserialize_with = "lenient_u16")]
            status_code: u16,
            #[serde(default, deserialize_with = "lenient_string")]
            body: String,
        }

        let wire = Wire::deserialize(deserializer)?;
        Ok(ToolResult {
            tool_name: wire.tool_name,
            method: wire.method,
            url: wire.url,
            status_code: wire.status_code,
            body: wire.body,
            json: OnceLock::new(),
        })
    }
}

/// A string, or `null`, or whatever else the server sent rendered back as JSON.
fn lenient_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    Ok(match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text,
        // A body that arrives as an embedded object or number is still a body:
        // hand back its JSON text so `json()` and `json_as()` keep working.
        Some(other) => other.to_string(),
    })
}

fn lenient_u16<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<u16, D::Error> {
    let number = lenient_i64(Option::<Value>::deserialize(deserializer)?).unwrap_or(0);
    Ok(number.clamp(0, i64::from(u16::MAX)) as u16)
}

fn lenient_u64<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<u64, D::Error> {
    let number = lenient_i64(Option::<Value>::deserialize(deserializer)?).unwrap_or(0);
    Ok(number.max(0) as u64)
}

fn lenient_opt_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    let number = lenient_i64(Option::<Value>::deserialize(deserializer)?);
    Ok(number.filter(|value| *value > 0).map(|value| value as u64))
}

fn lenient_i64(value: Option<Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|n| n as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// A long-running call: what ran, how it is going, and how it ended.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Task {
    /// Opaque id, unique within the project.
    pub task_id: String,
    /// Where the task is in its life.
    pub status: TaskStatus,
    /// Server-written progress or failure text. Render it; do not translate it.
    #[serde(default, deserialize_with = "lenient_string")]
    pub status_message: String,
    /// The tool this task is running, when it is a tool call.
    #[serde(default)]
    pub tool_name: Option<String>,
    /// The outcome, once the task completed. For a tool call this is a
    /// [`ToolResult`]; see [`Task::tool_result`].
    #[serde(default)]
    pub result: Option<Value>,
    /// Why it failed, once the task failed.
    #[serde(default)]
    pub error: Option<TaskError>,
    /// Who started it, when Frege recorded an actor.
    #[serde(default)]
    pub actor_email: Option<String>,
    /// Which door it came in through, for example `invoke`.
    #[serde(default)]
    pub door: Option<String>,
    /// How long to wait before polling again, in milliseconds. May change
    /// between polls; `0` means the server did not say. See
    /// [`poll_interval`](Self::poll_interval).
    #[serde(default, deserialize_with = "lenient_u64")]
    pub poll_interval_ms: u64,
    /// The task's time limit in milliseconds, if it has one. See
    /// [`ttl`](Self::ttl).
    #[serde(default, deserialize_with = "lenient_opt_u64")]
    pub ttl_ms: Option<u64>,
    /// Server-derived: whether this task will never change again.
    #[serde(default)]
    pub terminal: bool,
    /// RFC 3339 timestamp. Kept as text so this crate does not pick a date-time
    /// library for you; `time` and `chrono` both parse it in one call.
    #[serde(default, deserialize_with = "lenient_string")]
    pub created_at: String,
    /// RFC 3339 timestamp of the last change.
    #[serde(default, deserialize_with = "lenient_string")]
    pub updated_at: String,
}

impl Task {
    /// Whether the task will never change again.
    ///
    /// Trusts the server's own `terminal` flag first, so a status added after
    /// this SDK was published still stops the polling loop.
    pub fn is_terminal(&self) -> bool {
        self.terminal || self.status.is_terminal()
    }

    /// [`poll_interval_ms`](Self::poll_interval_ms) as a `Duration`. Zero when
    /// the server did not say, in which case
    /// [`Client::wait_for_task`](crate::Client::wait_for_task) uses its own
    /// floor.
    pub fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_interval_ms)
    }

    /// [`ttl_ms`](Self::ttl_ms) as a `Duration`.
    pub fn ttl(&self) -> Option<Duration> {
        self.ttl_ms.map(Duration::from_millis)
    }

    /// The tool call's result, for a task started by
    /// [`InvokeBuilder::send_as_task`](crate::InvokeBuilder::send_as_task).
    ///
    /// `Ok(None)` means the task has not produced a result yet.
    pub fn tool_result(&self) -> Result<Option<ToolResult>> {
        match &self.result {
            Some(value) => ToolResult::deserialize(value)
                .map(Some)
                .map_err(Error::Decode),
            None => Ok(None),
        }
    }
}

/// Why a task failed, in JSON-RPC error shape.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[non_exhaustive]
pub struct TaskError {
    /// JSON-RPC error code.
    #[serde(default)]
    pub code: i64,
    /// Human-readable failure text.
    #[serde(default, deserialize_with = "lenient_string")]
    pub message: String,
    /// Anything else the server attached.
    #[serde(default)]
    pub data: Option<Value>,
}

/// Where a [`Task`] is in its life.
///
/// Not `#[non_exhaustive]`: [`Other`](Self::Other) already carries every status
/// this SDK has not heard of, so matching all six arms really is exhaustive and
/// a second forward-compatibility mechanism would only cost you an unreachable
/// arm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStatus {
    /// Still running.
    Working,
    /// Blocked on something a human has to supply. Not terminal, but nothing
    /// this client can send will move it along.
    InputRequired,
    /// Finished; read [`Task::result`].
    Completed,
    /// Stopped because someone asked it to stop.
    Cancelled,
    /// Finished badly; read [`Task::error`].
    Failed,
    /// A status this version of the SDK does not know about.
    Other(String),
}

impl TaskStatus {
    /// Whether this status can still change.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Cancelled | TaskStatus::Failed
        )
    }

    fn from_wire(raw: &str) -> Self {
        match raw {
            "working" => TaskStatus::Working,
            "input_required" => TaskStatus::InputRequired,
            "completed" => TaskStatus::Completed,
            "cancelled" => TaskStatus::Cancelled,
            "failed" => TaskStatus::Failed,
            other => TaskStatus::Other(other.to_owned()),
        }
    }

    /// The wire representation.
    pub fn as_str(&self) -> &str {
        match self {
            TaskStatus::Working => "working",
            TaskStatus::InputRequired => "input_required",
            TaskStatus::Completed => "completed",
            TaskStatus::Cancelled => "cancelled",
            TaskStatus::Failed => "failed",
            TaskStatus::Other(other) => other,
        }
    }
}

impl FromStr for TaskStatus {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Ok(TaskStatus::from_wire(s))
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TaskStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        // Hand-written rather than derived so an unrecognised status becomes
        // `Other` instead of failing the whole response: a new status on the
        // server must not break a deployed client.
        let raw = String::deserialize(deserializer)?;
        Ok(TaskStatus::from_wire(&raw))
    }
}

impl Serialize for TaskStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_result_parses_the_json_string_body() {
        let result: ToolResult = serde_json::from_value(serde_json::json!({
            "tool_name": "get_account_profile",
            "method": "GET",
            "url": "https://api.broker.example/v1/profile",
            "status_code": 200,
            "body": "{\"id\":42,\"name\":\"Ada\"}",
        }))
        .expect("decodes");

        assert_eq!(result.json().and_then(|v| v["id"].as_i64()), Some(42));
        assert_eq!(result.body, "{\"id\":42,\"name\":\"Ada\"}");
        assert!(result.is_success());
    }

    #[test]
    fn tool_result_keeps_a_non_json_body_as_text() {
        let result: ToolResult = serde_json::from_value(serde_json::json!({
            "tool_name": "download_statement",
            "method": "GET",
            "url": "https://api.broker.example/v1/statement.csv",
            "status_code": 200,
            "body": "date,amount\n2026-08-01,12.5\n",
        }))
        .expect("decodes");

        assert!(result.json().is_none());
        assert!(result.body.starts_with("date,amount"));
    }

    /// A Go backend writes `null` for an absent pointer or an empty `any`, which
    /// is exactly what a 204 from the upstream produces. None of it may cost the
    /// caller the status code that did arrive.
    #[test]
    fn a_null_body_or_status_is_not_fatal() {
        let result: ToolResult = serde_json::from_value(serde_json::json!({
            "tool_name": "archive_order",
            "method": "DELETE",
            "url": null,
            "status_code": 204,
            "body": null,
        }))
        .expect("decodes");

        assert_eq!(result.status_code, 204);
        assert_eq!(result.body, "");
        assert!(result.json().is_none());
        assert!(result.is_success());

        let empty: ToolResult = serde_json::from_value(serde_json::json!({
            "tool_name": "archive_order",
            "status_code": null,
        }))
        .expect("decodes");
        assert_eq!(empty.status_code, 0);
        assert!(!empty.is_success());
    }

    /// An upstream body that arrives as an embedded object instead of a JSON
    /// string is still a body.
    #[test]
    fn a_non_string_body_is_kept_as_its_json_text() {
        let result: ToolResult = serde_json::from_value(serde_json::json!({
            "tool_name": "get_balance",
            "status_code": 200,
            "body": {"balance": 12},
        }))
        .expect("decodes");

        assert_eq!(result.body, r#"{"balance":12}"#);
        assert_eq!(result.json().expect("json")["balance"], 12);
    }

    #[test]
    fn a_null_poll_interval_or_ttl_is_not_fatal() {
        let task: Task = serde_json::from_value(serde_json::json!({
            "task_id": "task_01",
            "status": "working",
            "poll_interval_ms": null,
            "ttl_ms": null,
        }))
        .expect("decodes");

        assert_eq!(task.poll_interval_ms, 0);
        assert_eq!(task.poll_interval(), Duration::ZERO);
        assert_eq!(task.ttl_ms, None);
        assert_eq!(task.ttl(), None);
    }

    #[test]
    fn debug_never_prints_the_body_or_the_query_string() {
        let result: ToolResult = serde_json::from_value(serde_json::json!({
            "tool_name": "get_customer",
            "method": "GET",
            "url": "https://api.broker.example/v1/customer?access_token=sk_live_9",
            "status_code": 200,
            "body": "{\"customer_ssn\":\"078-05-1120\"}",
        }))
        .expect("decodes");

        let printed = format!("{result:?}");
        assert!(!printed.contains("078-05-1120"), "leaked: {printed}");
        assert!(!printed.contains("sk_live_9"), "leaked: {printed}");
        assert!(printed.contains("status_code: 200"), "{printed}");
        assert!(printed.contains("/v1/customer"), "{printed}");
    }

    #[test]
    fn json_as_reads_the_body_whether_or_not_json_was_touched() {
        #[derive(Deserialize, PartialEq, Debug)]
        struct Profile {
            id: i64,
        }

        let wire = serde_json::json!({
            "tool_name": "get_account_profile",
            "status_code": 200,
            "body": "{\"id\":42}",
        });

        let cold: ToolResult = serde_json::from_value(wire.clone()).expect("decodes");
        assert_eq!(
            cold.json_as::<Profile>().expect("decodes"),
            Profile { id: 42 }
        );

        let warm: ToolResult = serde_json::from_value(wire).expect("decodes");
        assert!(warm.json().is_some());
        assert_eq!(
            warm.json_as::<Profile>().expect("decodes"),
            Profile { id: 42 }
        );
    }

    #[test]
    fn a_tool_result_round_trips_through_serde() {
        let original: ToolResult = serde_json::from_value(serde_json::json!({
            "tool_name": "list_orders",
            "method": "GET",
            "url": "https://api.broker.example/v1/orders",
            "status_code": 200,
            "body": "[]",
        }))
        .expect("decodes");

        let text = serde_json::to_string(&original).expect("serializes");
        let again: ToolResult = serde_json::from_str(&text).expect("decodes");
        assert_eq!(again.status_code, 200);
        assert_eq!(again.body, "[]");
        assert_eq!(again.tool_name, "list_orders");
    }

    #[test]
    fn a_task_round_trips_through_serde() {
        let task: Task = serde_json::from_value(serde_json::json!({
            "task_id": "task_01",
            "status": "input_required",
            "poll_interval_ms": 1000,
            "ttl_ms": 300000,
        }))
        .expect("decodes");

        let text = serde_json::to_string(&task).expect("serializes");
        assert!(text.contains("\"status\":\"input_required\""), "{text}");
        let again: Task = serde_json::from_str(&text).expect("decodes");
        assert_eq!(again.status, TaskStatus::InputRequired);
        assert_eq!(again.ttl(), Some(Duration::from_secs(300)));
    }

    #[test]
    fn unknown_task_status_round_trips_as_other() {
        let status: TaskStatus = serde_json::from_str("\"paused\"").expect("decodes");
        assert_eq!(status, TaskStatus::Other("paused".to_owned()));
        assert!(!status.is_terminal());
        assert_eq!(status.to_string(), "paused");
        assert_eq!(
            serde_json::to_string(&status).expect("serializes"),
            "\"paused\""
        );
    }
}
