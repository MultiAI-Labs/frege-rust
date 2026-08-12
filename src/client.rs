//! The client, its builder, and the HTTP plumbing underneath.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::error::{ApiError, Error, Result};
use crate::invoke::InvokeBuilder;
use crate::models::{Operation, Task};
use crate::retry::{
    is_retryable_status, is_retryable_transport, retry_after, RetryPolicy, MAX_RETRY_AFTER,
};
use crate::token::{StaticToken, TokenSource};

/// Frege's production API.
pub const PRODUCTION_BASE_URL: &str = "https://frege.io";

/// Frege's development API.
pub const DEV_BASE_URL: &str = "https://frege.uz";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_USER_AGENT: &str = concat!("frege-rust/", env!("CARGO_PKG_VERSION"));

/// Polling bounds for [`Client::wait_for_task`]. The server's own
/// `poll_interval_ms` is honoured inside them; the floor keeps a zero or a
/// misconfigured value from turning into a busy loop against the API.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// The server's own cap on `limit` for the operations endpoint.
const OPERATIONS_PAGE: u32 = 500;

/// A client for one Frege environment, holding one credential.
///
/// Cloning is cheap: clones share the connection pool and the token source, so
/// build one per process and pass it around.
///
/// # Runtime requirements
///
/// Every method needs a Tokio runtime **with the time driver enabled** —
/// `#[tokio::main]` and `Runtime::new()` both give you one, but a hand-built
/// `Builder::new_current_thread().enable_io()` does not, and the first backoff
/// or task poll on such a runtime panics inside Tokio rather than returning an
/// error. Use `enable_all()`, or add `enable_time()`.
///
/// ```no_run
/// # async fn run() -> Result<(), frege::Error> {
/// let frege = frege::Client::new(std::env::var("FREGE_API_KEY").unwrap())?;
/// let result = frege.invoke(3, "get_account_profile").send().await?;
/// println!("upstream said {}: {}", result.status_code, result.body);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    base_url: Url,
    tokens: Arc<dyn TokenSource>,
    retry: RetryPolicy,
    total_timeout: Option<Duration>,
    user_agent: HeaderValue,
}

/// One answer from Frege, kept whole until the caller's layer decides what it
/// means. `Bytes` rather than `Vec<u8>` so the body is never copied on the way
/// out of `reqwest`.
struct Response {
    status: StatusCode,
    retry_after: Option<Duration>,
    body: Bytes,
}

impl Client {
    /// A client for production, authenticated with a project API key
    /// (`frege_sk_…`).
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        Client::builder().api_key(api_key).build()
    }

    /// Start configuring a client: a different environment, a custom token
    /// source, timeouts, retries.
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    /// The environment this client talks to.
    pub fn base_url(&self) -> &Url {
        &self.inner.base_url
    }

    /// The project's tools: names, upstream method and path, and the JSON
    /// Schema each one takes.
    ///
    /// Returns **every** tool, walking the server's pages until it has them all,
    /// so a spec larger than one page cannot come back silently truncated. Use
    /// [`list_operations_page`](Self::list_operations_page) when you would
    /// rather not build a thousand schemas at once.
    ///
    /// ```no_run
    /// # async fn run(frege: frege::Client) -> Result<(), frege::Error> {
    /// for op in frege.list_operations(3).await? {
    ///     println!("{:<24} {} {}", op.tool_name, op.method, op.path);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn list_operations(&self, project_id: i64) -> Result<Vec<Operation>> {
        let mut all: Vec<Operation> = Vec::new();
        let mut offset = 0u32;
        loop {
            let page = self
                .list_operations_page(project_id, OPERATIONS_PAGE, offset)
                .await?;
            // A short page is the last one. A page of exactly `limit` may or may
            // not be — the endpoint reports no total — so ask once more and let
            // an empty answer end it.
            let full = page.len() as u64 == u64::from(OPERATIONS_PAGE);
            all.extend(page);
            match offset.checked_add(OPERATIONS_PAGE) {
                Some(next) if full => offset = next,
                _ => return Ok(all),
            }
        }
    }

    /// One window of the project's tools, in the spec's own stable order.
    ///
    /// `limit` is capped at 500 by the server. A page shorter than `limit` is
    /// the last one; a page of exactly `limit` may still be the last, since the
    /// endpoint reports no total, so read on until one comes back short or
    /// empty.
    pub async fn list_operations_page(
        &self,
        project_id: i64,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Operation>> {
        let mut url = self.endpoint(&["v1", "projects", &project_id.to_string(), "operations"])?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string())
            .append_pair("offset", &offset.to_string());
        self.request(Method::GET, url, None).await
    }

    /// Run one of the project's tools.
    ///
    /// Returns a builder: add arguments, name the customer to act as, then
    /// [`send`](InvokeBuilder::send).
    ///
    /// ```no_run
    /// # async fn run(frege: frege::Client) -> Result<(), frege::Error> {
    /// let orders = frege
    ///     .invoke(3, "list_orders")
    ///     .arg("status", "filled")
    ///     .as_customer(4711)
    ///     .send()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The builder owns its own handle on the client (one atomic increment), so
    /// the call it produces is `'static`: fanning one out per customer is the
    /// ordinary case, and it must not need a borrow that outlives the loop.
    ///
    /// ```no_run
    /// # async fn run(frege: frege::Client, customers: Vec<i64>) -> Result<(), frege::Error> {
    /// let mut calls = tokio::task::JoinSet::new();
    /// for customer in customers {
    ///     calls.spawn(frege.invoke(3, "list_orders").as_customer(customer).send());
    /// }
    /// while let Some(finished) = calls.join_next().await {
    ///     let result = finished.expect("the task did not panic")?;
    ///     println!("upstream answered {}", result.status_code);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn invoke(&self, project_id: i64, tool_name: impl Into<String>) -> InvokeBuilder {
        InvokeBuilder::new(self.clone(), project_id, tool_name.into())
    }

    /// Recent long-running calls for this project, newest first.
    ///
    /// `limit` defaults to 50 on the server and is capped at 200.
    pub async fn list_tasks(&self, project_id: i64, limit: Option<u32>) -> Result<Vec<Task>> {
        let mut url = self.endpoint(&["v1", "projects", &project_id.to_string(), "tasks"])?;
        if let Some(limit) = limit {
            url.query_pairs_mut()
                .append_pair("limit", &limit.to_string());
        }
        self.request(Method::GET, url, None).await
    }

    /// The current state of one long-running call.
    pub async fn get_task(&self, project_id: i64, task_id: &str) -> Result<Task> {
        let url = self.endpoint(&["v1", "projects", &project_id.to_string(), "tasks", task_id])?;
        self.request(Method::GET, url, None).await
    }

    /// Ask a task to stop.
    ///
    /// Records the intent; nothing is killed mid-flight, so an upstream write
    /// already in progress is never left half-done. Poll the task to watch it
    /// reach `cancelled`. A task that already finished answers 404.
    pub async fn cancel_task(&self, project_id: i64, task_id: &str) -> Result<()> {
        let url = self.endpoint(&[
            "v1",
            "projects",
            &project_id.to_string(),
            "tasks",
            task_id,
            "cancel",
        ])?;
        // Not retried: a cancel is a write, and this client never repeats a
        // write on the caller's behalf.
        let response = self.send(Method::POST, url, None).await?;
        if response.status.is_success() {
            Ok(())
        } else {
            Err(api_error(&response))
        }
    }

    /// Poll a task until it stops moving, honouring the server's
    /// `poll_interval_ms`.
    ///
    /// Returns as soon as the task is terminal — or `input_required`, which is
    /// not terminal but is blocked on a human, so waiting longer cannot help.
    /// On timeout the task is left running: cancel it with
    /// [`cancel_task`](Self::cancel_task) if that is what you want.
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # async fn run(frege: frege::Client) -> Result<(), frege::Error> {
    /// let started = frege.invoke(3, "generate_statement").send_as_task().await?;
    /// let done = frege
    ///     .wait_for_task(3, &started.task_id, Duration::from_secs(120))
    ///     .await?;
    /// println!("{}: {}", done.status, done.status_message);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn wait_for_task(
        &self,
        project_id: i64,
        task_id: &str,
        timeout: Duration,
    ) -> Result<Task> {
        let started = Instant::now();
        loop {
            let task = self.get_task(project_id, task_id).await?;
            if task.is_terminal() || task.status == crate::TaskStatus::InputRequired {
                return Ok(task);
            }

            let interval = task
                .poll_interval()
                .clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL);
            if started.elapsed() + interval > timeout {
                return Err(Error::TaskTimeout {
                    task_id: task.task_id,
                    status: task.status,
                    waited: started.elapsed(),
                });
            }
            tokio::time::sleep(interval).await;
        }
    }

    pub(crate) fn endpoint(&self, segments: &[&str]) -> Result<Url> {
        // Percent-escaping (below) makes a hostile tool name harmless — `../..`
        // stays inside the path it was put in. These three are the ones escaping
        // cannot save, because the URL parser removes them *after* escaping: an
        // empty segment doubles a slash and `.`/`..` walk up. Each one silently
        // calls an endpoint other than the one the caller named, and `cancel_task`
        // is a write, so this refuses instead of shrugging.
        for segment in segments {
            if matches!(*segment, "" | "." | "..") {
                return Err(Error::Config(format!(
                    "{segment:?} cannot be used in a Frege URL path: it would address a \
                     different endpoint than the one named"
                )));
            }
        }

        let mut url = self.inner.base_url.clone();
        {
            // Only a URL that cannot be a base at all (`mailto:`, `data:`) fails
            // here, and `build()` already refused those. Kept because the API
            // returns a Result, not because a path is a problem: a base URL of
            // `https://gateway.example/frege/` is supported and tested.
            let mut path = url.path_segments_mut().map_err(|()| {
                Error::Config(format!(
                    "base URL {} cannot be a base for a request path",
                    self.inner.base_url
                ))
            })?;
            // A base URL of "https://frege.io/" ends in an empty segment; left
            // in place it would produce "//v1/projects".
            path.pop_if_empty().extend(segments);
        }
        Ok(url)
    }

    /// Send a request and unwrap the `{"data": …}` envelope.
    pub(crate) async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<Bytes>,
    ) -> Result<T> {
        let response = self.send(method, url, body).await?;
        if !response.status.is_success() {
            return Err(api_error(&response));
        }

        #[derive(Deserialize)]
        struct Envelope<T> {
            data: T,
        }

        serde_json::from_slice::<Envelope<T>>(&response.body)
            .map(|envelope| envelope.data)
            .map_err(Error::Decode)
    }

    /// One HTTP round trip, with retries for the requests that may safely be
    /// repeated.
    async fn send(&self, method: Method, url: Url, body: Option<Bytes>) -> Result<Response> {
        // The retry decision lives here, not at the call sites, so it cannot be
        // forgotten by a future endpoint: only GET is idempotent. Invoking a
        // tool spends a customer's credential against a real API and may move
        // money — repeating one because a gateway hiccuped could place the same
        // order twice.
        let retryable = method == Method::GET;
        let mut attempt = 0u32;

        let started = Instant::now();
        let deadline = self.inner.total_timeout.map(|total| started + total);

        loop {
            let token = self.inner.tokens.token().await.map_err(Error::Token)?;

            let mut request = self
                .inner
                .http
                .request(method.clone(), url.clone())
                .header(ACCEPT, HeaderValue::from_static("application/json"))
                .header(USER_AGENT, self.inner.user_agent.clone())
                .header(AUTHORIZATION, bearer(&token)?);
            if let Some(body) = &body {
                // `Bytes` clones by bumping a refcount, so carrying the body
                // through a loop that may repeat costs nothing.
                request = request
                    .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                    .body(body.clone());
            }

            let response = match before_deadline(deadline, started, request.send()).await? {
                Ok(response) => response,
                Err(err) => {
                    if retryable
                        && self.inner.retry.attempts_left(attempt)
                        && is_retryable_transport(&err)
                        && sleep_before_retry(deadline, self.inner.retry.backoff(attempt)).await
                    {
                        attempt += 1;
                        continue;
                    }
                    return Err(Error::Transport(err));
                }
            };

            let status = response.status();
            let hinted = retry_after(response.headers());
            if retryable && self.inner.retry.attempts_left(attempt) && is_retryable_status(status) {
                // A server asking for a long pause is answered by handing the
                // caller the error — with the pause attached, so they can
                // schedule the work — not by sleeping through it inside their
                // request handler.
                if hinted.unwrap_or_default() <= MAX_RETRY_AFTER {
                    // The header raises the wait, never lowers it: `Retry-After: 0`
                    // from an overloaded gateway would otherwise delete the
                    // backoff and the jitter with it, turning the whole fleet
                    // into the synchronised stampede they exist to prevent.
                    let wait = hinted
                        .unwrap_or_default()
                        .max(self.inner.retry.backoff(attempt));
                    if sleep_before_retry(deadline, wait).await {
                        attempt += 1;
                        continue;
                    }
                }
            }

            let body = before_deadline(deadline, started, response.bytes())
                .await?
                .map_err(Error::Transport)?;
            return Ok(Response {
                status,
                retry_after: hinted,
                body,
            });
        }
    }
}

/// Run one step of a call under the whole call's deadline, when there is one.
async fn before_deadline<F: Future>(
    deadline: Option<Instant>,
    started: Instant,
    step: F,
) -> Result<F::Output> {
    let Some(deadline) = deadline else {
        return Ok(step.await);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(left, step)
        .await
        .map_err(|_| Error::DeadlineExceeded {
            waited: started.elapsed(),
        })
}

/// Wait out a backoff. `false` means the deadline would pass first, so the
/// caller should give up and return what it already has.
async fn sleep_before_retry(deadline: Option<Instant>, wait: Duration) -> bool {
    if let Some(deadline) = deadline {
        match Instant::now().checked_add(wait) {
            Some(wake) if wake < deadline => {}
            _ => return false,
        }
    }
    tokio::time::sleep(wait).await;
    true
}

// Hand-written: a derived Debug on the inner struct would print whatever the
// token source prints, and a client is exactly the thing people dump into logs.
impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &self.inner.base_url.as_str())
            .field("token", &"<redacted>")
            .field("retry", &self.inner.retry)
            .finish()
    }
}

/// Configures a [`Client`].
///
/// ```no_run
/// # use std::time::Duration;
/// # fn run() -> Result<(), frege::Error> {
/// let frege = frege::Client::builder()
///     .api_key("frege_sk_…")
///     .base_url(frege::DEV_BASE_URL)
///     .timeout(Duration::from_secs(10))
///     .retry(frege::RetryPolicy::default().max_retries(4))
///     .build()?;
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct ClientBuilder {
    base_url: Option<String>,
    tokens: Option<Arc<dyn TokenSource>>,
    timeout: Option<Duration>,
    total_timeout: Option<Duration>,
    retry: Option<RetryPolicy>,
    http: Option<reqwest::Client>,
    user_agent: Option<String>,
}

impl ClientBuilder {
    /// Authenticate with a project API key (`frege_sk_…`).
    #[must_use]
    pub fn api_key(self, api_key: impl Into<String>) -> Self {
        self.token_source(StaticToken::new(api_key))
    }

    /// Authenticate with your own [`TokenSource`], for a credential that
    /// rotates.
    #[must_use]
    pub fn token_source(mut self, tokens: impl TokenSource) -> Self {
        self.tokens = Some(Arc::new(tokens));
        self
    }

    /// Point at an environment other than production. See
    /// [`DEV_BASE_URL`].
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Timeout for **one** HTTP attempt (default 30s).
    ///
    /// A retried `GET` gets this budget again on every attempt, so the wall
    /// clock a caller actually waits is this times the number of attempts, plus
    /// the backoff in between: with the defaults, up to about 90 seconds. Bound
    /// the whole call with [`total_timeout`](Self::total_timeout).
    ///
    /// Ignored when you supply your own [`http_client`](Self::http_client),
    /// which carries its own timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Bound the whole call — every attempt and every backoff between them
    /// (default: unbounded, so only [`timeout`](Self::timeout) applies, and it
    /// applies per attempt).
    ///
    /// This is the deadline a caller inside a request handler cares about. When
    /// it elapses the call fails with [`Error::DeadlineExceeded`] and nothing
    /// further is attempted; a backoff that would outlast it is not slept
    /// through at all.
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # fn run() -> Result<(), frege::Error> {
    /// let frege = frege::Client::builder()
    ///     .api_key("frege_sk_…")
    ///     .timeout(Duration::from_secs(10))         // one attempt
    ///     .total_timeout(Duration::from_secs(15))   // the whole call
    ///     .build()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Unlike [`timeout`](Self::timeout), this is enforced by the SDK, so it
    /// still holds when you bring your own [`http_client`](Self::http_client).
    #[must_use]
    pub fn total_timeout(mut self, total_timeout: Duration) -> Self {
        self.total_timeout = Some(total_timeout);
        self
    }

    /// Replace the retry policy. See [`RetryPolicy`] for what is retried.
    #[must_use]
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Supply a preconfigured `reqwest` client: proxies, custom roots, your own
    /// connection pool.
    #[must_use]
    pub fn http_client(mut self, http: reqwest::Client) -> Self {
        self.http = Some(http);
        self
    }

    /// Prefix the `User-Agent` with your own application's name, keeping the
    /// SDK's own identity on the end.
    #[must_use]
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    /// Build the client.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when no token was supplied, when the base URL does not
    /// parse or is not http(s), or when the HTTP client cannot be built.
    pub fn build(self) -> Result<Client> {
        let tokens = self.tokens.ok_or_else(|| {
            Error::Config(
                "no credential: call api_key() with a frege_sk_… key, or token_source()".to_owned(),
            )
        })?;

        let raw = self
            .base_url
            .unwrap_or_else(|| PRODUCTION_BASE_URL.to_owned());
        let base_url = Url::parse(raw.trim_end_matches('/'))
            .map_err(|err| Error::Config(format!("base URL {raw:?} is not a URL: {err}")))?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(Error::Config(format!(
                "base URL {raw:?} must be http or https"
            )));
        }

        let user_agent = match self.user_agent {
            Some(prefix) => format!("{prefix} {DEFAULT_USER_AGENT}"),
            None => DEFAULT_USER_AGENT.to_owned(),
        };
        let user_agent = HeaderValue::from_str(&user_agent).map_err(|_| {
            Error::Config("user agent contains invalid header characters".to_owned())
        })?;

        let http = match self.http {
            Some(http) => http,
            None => reqwest::Client::builder()
                .timeout(self.timeout.unwrap_or(DEFAULT_TIMEOUT))
                .build()
                .map_err(|err| Error::Config(format!("could not build the HTTP client: {err}")))?,
        };

        Ok(Client {
            inner: Arc::new(Inner {
                http,
                base_url,
                tokens,
                retry: self.retry.unwrap_or_default(),
                total_timeout: self.total_timeout,
                user_agent,
            }),
        })
    }
}

impl fmt::Debug for ClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientBuilder")
            .field("base_url", &self.base_url)
            .field("token", &self.tokens.as_ref().map(|_| "<redacted>"))
            .field("timeout", &self.timeout)
            .field("total_timeout", &self.total_timeout)
            .field("retry", &self.retry)
            .finish()
    }
}

/// The `Authorization` value, marked sensitive so it is redacted by anything
/// that inspects the headers. The error deliberately says nothing about the
/// token's contents.
fn bearer(token: &str) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
        Error::Config(
            "the API token contains characters that cannot be sent in a header".to_owned(),
        )
    })?;
    value.set_sensitive(true);
    Ok(value)
}

/// Turn a non-2xx response from Frege into an [`Error::Api`].
fn api_error(response: &Response) -> Error {
    let (status, body) = (response.status, &response.body[..]);

    #[derive(Deserialize, Default)]
    struct Envelope {
        #[serde(default)]
        error: Payload,
    }

    #[derive(Deserialize, Default)]
    struct Payload {
        #[serde(default)]
        code: String,
        #[serde(default)]
        message: String,
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        fields: BTreeMap<String, String>,
    }

    let payload = serde_json::from_slice::<Envelope>(body)
        .unwrap_or_default()
        .error;

    ApiError {
        status: status.as_u16(),
        code: if payload.code.is_empty() {
            "unknown".to_owned()
        } else {
            payload.code
        },
        // A proxy in front of Frege can answer with HTML that has no envelope
        // at all; showing that body beats reporting an empty message.
        message: if payload.message.is_empty() {
            summarize(body, status)
        } else {
            payload.message
        },
        request_id: payload.request_id,
        fields: payload.fields,
        // Kept rather than dropped: a caller told to come back in two minutes
        // cannot act on that if only the sleeping code ever saw it.
        retry_after: response.retry_after,
    }
    .into()
}

fn summarize(body: &[u8], status: StatusCode) -> String {
    const MAX_CHARS: usize = 512;

    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return status
            .canonical_reason()
            .unwrap_or("the server gave no details")
            .to_owned();
    }
    if trimmed.chars().count() <= MAX_CHARS {
        return trimmed.to_owned();
    }
    let mut short: String = trimmed.chars().take(MAX_CHARS).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(base_url: &str) -> Client {
        Client::builder()
            .api_key("frege_sk_test")
            .base_url(base_url)
            .build()
            .expect("builds")
    }

    #[test]
    fn endpoints_keep_a_base_path_and_escape_segments() {
        let frege = client("https://gateway.example/frege/");
        let url = frege
            .endpoint(&["v1", "projects", "3", "tools", "list orders", "invoke"])
            .expect("endpoint");
        assert_eq!(
            url.as_str(),
            "https://gateway.example/frege/v1/projects/3/tools/list%20orders/invoke"
        );
    }

    #[test]
    fn a_client_needs_a_credential_and_a_web_url() {
        assert!(Client::builder().build().is_err());
        assert!(Client::builder()
            .api_key("frege_sk_test")
            .base_url("ftp://frege.io")
            .build()
            .is_err());
    }

    /// Escaping keeps a hostile name inside the path it was given; these three
    /// are the ones escaping cannot save, because the URL parser resolves them
    /// afterwards and the call would land on a different endpoint.
    #[test]
    fn a_segment_that_would_rewrite_the_url_is_refused() {
        let frege = client("https://frege.io");
        for hostile in ["", ".", ".."] {
            let err = frege
                .endpoint(&["v1", "projects", "3", "tools", hostile, "invoke"])
                .expect_err("refused");
            assert!(matches!(err, Error::Config(_)), "{err:?}");
        }

        // The dangerous-looking ones are fine: they escape and stay put.
        let url = frege
            .endpoint(&[
                "v1",
                "projects",
                "3",
                "tools",
                "../../v1/superadmin",
                "invoke",
            ])
            .expect("escaped");
        assert_eq!(
            url.as_str(),
            "https://frege.io/v1/projects/3/tools/..%2F..%2Fv1%2Fsuperadmin/invoke"
        );
    }

    #[test]
    fn debug_never_prints_the_token() {
        let printed = format!("{:?}", client("https://frege.io"));
        assert!(!printed.contains("frege_sk_test"), "leaked: {printed}");
    }

    fn response(status: StatusCode, body: &'static str) -> Response {
        Response {
            status,
            retry_after: None,
            body: Bytes::from_static(body.as_bytes()),
        }
    }

    #[test]
    fn a_body_without_an_envelope_still_becomes_a_useful_error() {
        let err = api_error(&response(StatusCode::BAD_GATEWAY, "<html>nginx</html>"));
        let api = err.api().expect("api error");
        assert_eq!(api.status, 502);
        assert_eq!(api.code, "unknown");
        assert!(api.message.contains("nginx"));
    }

    #[test]
    fn a_rate_limit_carries_the_pause_the_server_asked_for() {
        let mut rate_limited = response(StatusCode::TOO_MANY_REQUESTS, "");
        rate_limited.retry_after = Some(Duration::from_secs(120));

        let err = api_error(&rate_limited);
        assert_eq!(err.retry_after(), Some(Duration::from_secs(120)));
        assert!(err.api().expect("api error").is_rate_limited());
        assert!(err.to_string().contains("retry after"), "{err}");
    }
}
