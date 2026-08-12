//! Error types.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use crate::models::{TaskStatus, ToolResult};

/// A boxed error, used for failures that come from caller-supplied code such as
/// a custom [`TokenSource`](crate::TokenSource).
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// `Result` with this crate's [`Error`] as the default error type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong in this client.
///
/// The three failures worth telling apart are [`Error::Transport`] (the call
/// never got an answer), [`Error::Api`] (Frege refused the call) and
/// [`Error::Upstream`] (Frege ran the tool and the customer's own API answered
/// with a non-2xx). They mean different things to a caller: retry, fix the
/// request, and look at the third party respectively.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The client was handed something unusable: a base URL that is not http(s),
    /// a missing token, or a tool name or task id that cannot be put in a URL
    /// path.
    #[error("frege: invalid client configuration: {0}")]
    Config(String),

    /// The [`TokenSource`](crate::TokenSource) could not produce a bearer token.
    ///
    /// The cause is interpolated as well as kept as
    /// [`source`](std::error::Error::source), because the operator reading this
    /// usually has only `{}` in front of them.
    #[error("frege: could not obtain an API token: {0}")]
    Token(#[source] BoxError),

    /// The request never produced an HTTP response: DNS, connect, TLS, or the
    /// client timeout elapsed.
    #[error("frege: request to Frege failed: {0}")]
    Transport(#[source] reqwest::Error),

    /// Tool arguments could not be turned into JSON.
    #[error("frege: could not serialize the tool arguments: {0}")]
    Encode(#[source] serde_json::Error),

    /// Tool arguments were valid JSON but not a JSON object.
    #[error("frege: {0}")]
    InvalidArguments(String),

    /// A response body was not the shape this SDK expects.
    #[error("frege: could not decode the response from Frege: {0}")]
    Decode(#[source] serde_json::Error),

    /// Frege itself answered with a non-2xx status. The tool did not run.
    #[error("frege: {0}")]
    Api(Box<ApiError>),

    /// The tool ran and the upstream API answered with a non-2xx status.
    ///
    /// Only produced on demand, by
    /// [`ToolResult::error_for_upstream_status`]; a plain
    /// [`send`](crate::InvokeBuilder::send) hands back the [`ToolResult`] so the
    /// caller can read the upstream's own body.
    #[error("frege: tool `{}` ran and the upstream answered {}", .0.tool_name, .0.status_code)]
    Upstream(Box<ToolResult>),

    /// The call outlived
    /// [`ClientBuilder::total_timeout`](crate::ClientBuilder::total_timeout),
    /// counting every attempt and every backoff between them.
    ///
    /// Only produced when that bound is set; by default a call is bounded per
    /// attempt instead, by
    /// [`ClientBuilder::timeout`](crate::ClientBuilder::timeout).
    #[error("frege: the call did not finish within {waited:.1?}")]
    DeadlineExceeded {
        /// How long the whole call, retries included, had taken when it was cut
        /// off.
        waited: Duration,
    },

    /// [`Client::wait_for_task`](crate::Client::wait_for_task) gave up before
    /// the task stopped moving.
    #[error("frege: task {task_id} was still `{status}` after {waited:.1?}")]
    TaskTimeout {
        /// The task that was being followed. It is still running: use
        /// [`Client::cancel_task`](crate::Client::cancel_task) to stop it.
        task_id: String,
        /// Its status at the last poll.
        status: TaskStatus,
        /// How long the wait lasted.
        waited: Duration,
    },
}

impl Error {
    /// The [`ApiError`] inside, when Frege refused the call.
    pub fn api(&self) -> Option<&ApiError> {
        match self {
            Error::Api(err) => Some(err),
            _ => None,
        }
    }

    /// The upstream's own response, when the tool ran and the third-party API
    /// answered with a non-2xx status.
    pub fn upstream(&self) -> Option<&ToolResult> {
        match self {
            Error::Upstream(result) => Some(result),
            _ => None,
        }
    }

    /// Frege's HTTP status, when this is an [`Error::Api`] — and only then.
    ///
    /// Deliberately not the upstream's status: read that from
    /// [`Error::upstream`], which keeps the two apart.
    pub fn status(&self) -> Option<u16> {
        self.api().map(|err| err.status)
    }

    /// The request id Frege stamped on the failing call. This is the value
    /// support asks for, so surface it in your logs.
    ///
    /// `None` for every variant except [`Error::Api`]: the other failures never
    /// reached Frege, or never came back from it with an envelope.
    pub fn request_id(&self) -> Option<&str> {
        self.api().and_then(|err| err.request_id.as_deref())
    }

    /// How long Frege asked the caller to wait, from the `Retry-After` header on
    /// its own refusal — a 429, usually.
    ///
    /// The client sleeps through a short one itself on an idempotent `GET`. A
    /// pause too long to hold a request handler for is handed to you here
    /// instead, so you can schedule the work rather than block on it.
    pub fn retry_after(&self) -> Option<Duration> {
        self.api().and_then(|err| err.retry_after)
    }

    /// Whether **Frege** rejected the token (HTTP 401).
    ///
    /// `false` for an upstream 401, which is the third party rejecting the
    /// customer's own credential, not Frege rejecting yours: read that from
    /// [`Error::upstream`] or [`ToolResult::status_code`].
    pub fn is_auth(&self) -> bool {
        self.status() == Some(401)
    }
}

impl From<ApiError> for Error {
    fn from(err: ApiError) -> Self {
        Error::Api(Box::new(err))
    }
}

/// A non-2xx response from Frege itself, decoded from the `error` envelope.
///
/// This is Frege refusing the call — an unknown tool, a missing argument, a
/// rejected token. It is never the upstream API's own failure; that arrives as
/// a [`ToolResult`] with a non-2xx [`status_code`](ToolResult::status_code).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ApiError {
    /// Frege's HTTP status.
    pub status: u16,
    /// Stable machine-readable code, for example `validation_failed` or
    /// `not_found`.
    pub code: String,
    /// Human-readable explanation, written by the server.
    pub message: String,
    /// The id of the failing request. Quote it to support.
    pub request_id: Option<String>,
    /// Per-field complaints on a validation failure, keyed by argument name.
    pub fields: BTreeMap<String, String>,
    /// What the server's `Retry-After` header asked for, when it sent one.
    ///
    /// Present on the 429 that this client decided not to sleep through. Without
    /// it a caller told to come back in two minutes has no way to learn that.
    pub retry_after: Option<Duration>,
}

impl ApiError {
    /// Whether the token was rejected (HTTP 401).
    pub fn is_auth(&self) -> bool {
        self.status == 401
    }

    /// Whether the caller may not do this (HTTP 403).
    pub fn is_forbidden(&self) -> bool {
        self.status == 403
    }

    /// Whether the project, tool or task does not exist (HTTP 404).
    pub fn is_not_found(&self) -> bool {
        self.status == 404
    }

    /// Whether the arguments were rejected (HTTP 422). See [`fields`](Self::fields).
    pub fn is_validation(&self) -> bool {
        self.status == 422
    }

    /// Whether the caller is being rate limited (HTTP 429). See
    /// [`retry_after`](Self::retry_after) for when to come back.
    pub fn is_rate_limited(&self) -> bool {
        self.status == 429
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: {}", self.status, self.code, self.message)?;
        if !self.fields.is_empty() {
            let joined = self
                .fields
                .iter()
                .map(|(name, problem)| format!("{name}: {problem}"))
                .collect::<Vec<_>>()
                .join("; ");
            write!(f, " ({joined})")?;
        }
        if let Some(retry_after) = self.retry_after {
            write!(f, " [retry after {retry_after:.0?}]")?;
        }
        if let Some(request_id) = &self.request_id {
            write!(f, " [request_id {request_id}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}
