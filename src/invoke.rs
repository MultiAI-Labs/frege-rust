//! Building one tool call.

use std::fmt;

use bytes::Bytes;
use reqwest::Method;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::client::Client;
use crate::error::{Error, Result};
use crate::models::{Task, ToolResult};

/// A tool call being assembled. Created by [`Client::invoke`].
///
/// Arguments are keyed by the tool's `input_schema`, which
/// [`Client::list_operations`] hands you.
///
/// The builder owns its handle on the client rather than borrowing it, so the
/// future from [`send`](Self::send) is `'static`: it can be spawned, put in a
/// `JoinSet`, or stored in a struct with no lifetime to thread through. Fanning
/// one call out per customer is the ordinary use of this crate; see
/// [`Client::invoke`].
///
/// `Debug` prints the tool and the customer but **not** the arguments. They are
/// the OTPs, account numbers and amounts this product moves, and a builder
/// reaches a log through `tracing` or a panic message more easily than anyone
/// intends.
pub struct InvokeBuilder {
    client: Client,
    project_id: i64,
    tool_name: String,
    // Serialization failures are held here and surfaced at send(), so the
    // builder chain stays a chain.
    arguments: Result<Map<String, Value>>,
    client_id: Option<i64>,
}

impl InvokeBuilder {
    pub(crate) fn new(client: Client, project_id: i64, tool_name: String) -> Self {
        InvokeBuilder {
            client,
            project_id,
            tool_name,
            arguments: Ok(Map::new()),
            client_id: None,
        }
    }

    /// Set one argument.
    ///
    /// A value that serializes to `null` is **dropped** rather than sent. An
    /// omitted argument tells the upstream to use its own default; an explicit
    /// `null` usually means something else entirely, and often something the
    /// upstream rejects.
    #[must_use]
    pub fn arg(mut self, name: impl Into<String>, value: impl Serialize) -> Self {
        let value = match serde_json::to_value(value) {
            Ok(value) => value,
            Err(err) => {
                if self.arguments.is_ok() {
                    self.arguments = Err(Error::Encode(err));
                }
                return self;
            }
        };
        if value.is_null() {
            return self;
        }
        if let Ok(arguments) = &mut self.arguments {
            arguments.insert(name.into(), value);
        }
        self
    }

    /// Set one argument if you have a value for it, skip it otherwise.
    ///
    /// The same rule as [`arg`](Self::arg), spelled for `Option`s that come
    /// from your own config or request.
    #[must_use]
    pub fn maybe_arg(self, name: impl Into<String>, value: Option<impl Serialize>) -> Self {
        match value {
            Some(value) => self.arg(name, value),
            None => self,
        }
    }

    /// Replace every argument at once with anything that serializes to a JSON
    /// object — a `serde_json::json!` literal, or a struct of your own.
    ///
    /// `null` members are dropped, exactly as in [`arg`](Self::arg).
    #[must_use]
    pub fn arguments(mut self, arguments: impl Serialize) -> Self {
        match serde_json::to_value(arguments) {
            Ok(Value::Object(object)) => {
                self.arguments = Ok(object
                    .into_iter()
                    .filter(|(_, value)| !value.is_null())
                    .collect());
            }
            Ok(other) => {
                self.arguments = Err(Error::InvalidArguments(format!(
                    "tool arguments must be a JSON object, got {}",
                    kind_of(&other)
                )));
            }
            Err(err) => self.arguments = Err(Error::Encode(err)),
        }
        self
    }

    /// Run the tool as one connected end-customer, spending **that person's**
    /// stored upstream credential instead of the project's own.
    ///
    /// This is the point of Frege: one service, one project key, acting for any
    /// customer who has connected their account — and both parties land in the
    /// audit trail, the key as the actor and the customer as the account that
    /// was reached.
    ///
    /// Required on a self-serve project, which has no project-level credential
    /// by design. The id is the customer's id in Frege, not their id at the
    /// upstream.
    #[must_use]
    pub fn as_customer(mut self, client_id: i64) -> Self {
        self.client_id = Some(client_id);
        self
    }

    /// Run the tool now and wait for the upstream's answer.
    ///
    /// The returned [`ToolResult`] carries the **upstream's** status and body.
    /// A tool that does not exist, an argument the schema rejects, or a token
    /// Frege refuses comes back as [`Error::Api`] instead.
    ///
    /// This request is never retried automatically: see [`RetryPolicy`](crate::RetryPolicy).
    pub async fn send(self) -> Result<ToolResult> {
        let (client, url, body) = self.finish(false)?;
        client.request(Method::POST, url, Some(body)).await
    }

    /// Hand the call to Frege and get a [`Task`] back straight away.
    ///
    /// For work that outlives an HTTP request — a report, a transfer, anything
    /// where holding a connection open is what breaks first. Follow it with
    /// [`Client::wait_for_task`](crate::Client::wait_for_task), and read the
    /// outcome from [`Task::tool_result`].
    pub async fn send_as_task(self) -> Result<Task> {
        let (client, url, body) = self.finish(true)?;
        client.request(Method::POST, url, Some(body)).await
    }

    fn finish(self, run_async: bool) -> Result<(Client, reqwest::Url, Bytes)> {
        let InvokeBuilder {
            client,
            project_id,
            tool_name,
            arguments,
            client_id,
        } = self;

        // Any failure from `arg`/`arguments` surfaces here, unchanged.
        let arguments = arguments?;

        let url = client.endpoint(&[
            "v1",
            "projects",
            &project_id.to_string(),
            "tools",
            &tool_name,
            "invoke",
        ])?;

        #[derive(Serialize)]
        struct Request<'a> {
            arguments: &'a Map<String, Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            client_id: Option<i64>,
            #[serde(rename = "async", skip_serializing_if = "std::ops::Not::not")]
            run_async: bool,
        }

        let body = serde_json::to_vec(&Request {
            arguments: &arguments,
            client_id,
            run_async,
        })
        .map_err(Error::Encode)?;

        Ok((client, url, Bytes::from(body)))
    }
}

// Hand-written: see the type's own documentation. Three other `Debug` impls in
// this crate exist to keep a credential out of a log; this is the one that holds
// the caller's own secrets.
impl fmt::Debug for InvokeBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let arguments = match &self.arguments {
            Ok(arguments) => format!("<{} redacted>", arguments.len()),
            Err(err) => format!("<invalid: {err}>"),
        };
        f.debug_struct("InvokeBuilder")
            .field("project_id", &self.project_id)
            .field("tool_name", &self.tool_name)
            .field("client_id", &self.client_id)
            .field("arguments", &arguments)
            .finish()
    }
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
