# frege

A Rust client for the [Frege](https://frege.io) API.

Frege turns a business's OpenAPI spec into callable tools and runs them against
the upstream API with the right credential injected. This crate lets ordinary
code — a backend service, a cron job, a voice agent — call those tools directly,
with no AI model in the loop.

Async, typed, `rustls` only, and thin: `reqwest`, `serde` and `thiserror`.

## Install

```toml
[dependencies]
frege = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "time"] }
serde_json = "1"     # for json!(…) argument literals
```

Every method needs a Tokio runtime with the **time driver** on, which is what
`#[tokio::main]` gives you; a hand-built `new_current_thread().enable_io()`
runtime panics on the first backoff.

Nothing else is needed. `reqwest`, `serde_json::{json, Map, Value}` and the
`async_trait` attribute are all re-exported — reach for `frege::reqwest::Client`
and `frege::async_trait` rather than adding your own copies. This crate is built
on **`reqwest` 0.13**, and two major versions of it in one tree are two different
types, which the compiler reports as the baffling `expected reqwest::Client,
found reqwest::Client`.

Before the first crates.io release, point at the repository instead:

```toml
frege = { git = "https://github.com/MultiAI-Labs/frege-rust" }
```

## Thirty seconds

Mint a key in the dashboard (**Project → API keys**). It is shown once, starts
with `frege_sk_`, and belongs to that one project.

```rust,no_run
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let frege = frege::Client::new(std::env::var("FREGE_API_KEY")?)?;

    // 3 is the project id, from the dashboard URL.
    let profile = frege.invoke(3, "get_account_profile").send().await?;

    println!("upstream answered {}", profile.status_code);
    println!("{}", profile.body);
    Ok(())
}
```

That is the whole setup. A key can list a project's tools and run them, bounded
by the project's write policy, and nothing else. Keep it secret like a password;
revoke it in the dashboard if it leaks.

## Auth

The `Authorization: Bearer …` header is filled by a
[`TokenSource`](https://docs.rs/frege/latest/frege/trait.TokenSource.html). A
project API key is a fixed one, and these two lines build the same client:

```rust,no_run
# fn main() -> Result<(), frege::Error> {
let shorthand = frege::Client::new("frege_sk_…")?;
let spelled_out = frege::Client::builder().api_key("frege_sk_…").build()?;
# Ok(())
# }
```

A user access token works too, and so does anything you can mint on demand.
`token()` is called once per attempt, so a rotating credential stays fresh
without the client knowing how it rotates — cache inside your implementation,
since this is on the hot path of every call:

```rust,no_run
use frege::{async_trait, BoxError, TokenSource};

struct VaultToken { /* your cache, your refresh */ }

#[async_trait]
impl TokenSource for VaultToken {
    async fn token(&self) -> Result<String, BoxError> {
        Ok("frege_sk_…".to_owned())
    }
}

# fn main() -> Result<(), frege::Error> {
let frege = frege::Client::builder()
    .token_source(VaultToken {})
    .build()?;

// An Arc of a source is a source, for one you already share with a refresh task.
let shared = std::sync::Arc::new(VaultToken {});
let frege = frege::Client::builder().token_source(shared).build()?;
# Ok(())
# }
```

The token is never logged, never printed by `Debug`, and never included in an
error message. Neither are your tool arguments: `Debug` on the invoke builder
prints the tool and the customer, never the OTP or the account number.

## Acting as one of your customers

This is the point of Frege. `as_customer` runs the tool with **that person's**
stored upstream credential instead of the project's own, so one service with one
project key can act for any customer who has connected their account — and both
parties land in the audit trail, the key as the actor and the customer as the
account that was reached.

```rust,no_run
# async fn run(frege: frege::Client) -> Result<(), frege::Error> {
let orders = frege
    .invoke(3, "list_orders")
    .arg("status", "filled")
    .arg("limit", 20)
    .as_customer(4711)      // the customer's id in Frege
    .send()
    .await?;
# Ok(())
# }
```

The builder owns its handle on the client, so the future is `'static` and one
call per customer can go out at once:

```rust,no_run
# async fn run(frege: frege::Client, customers: Vec<i64>) -> Result<(), frege::Error> {
let mut calls = tokio::task::JoinSet::new();
for customer in customers {
    calls.spawn(frege.invoke(3, "list_orders").as_customer(customer).send());
}
while let Some(finished) = calls.join_next().await {
    let result = finished.expect("the task did not panic")?;
    println!("upstream answered {}", result.status_code);
}
# Ok(())
# }
```

On a self-serve project this is **required**: every credential belongs to an
individual end customer, so there is no project-level credential to fall back
on, and omitting it comes back as a validation error saying so.

Arguments are keyed by the tool's `input_schema`. A `None` argument is dropped
rather than sent as `null`, because an omitted argument means "use the upstream
default" and a `null` usually does not:

```rust,no_run
# async fn run(frege: frege::Client, since: Option<String>) -> Result<(), frege::Error> {
frege
    .invoke(3, "list_orders")
    .arg("status", "filled")
    .maybe_arg("since", since)   // skipped when None
    .send()
    .await?;

// Or set them all at once, from a json! literal or a struct of your own:
frege
    .invoke(3, "place_order")
    .arguments(serde_json::json!({"symbol": "AAPL", "quantity": 10}))
    .send()
    .await?;
# Ok(())
# }
```

## Two statuses, never flattened

A successful call gives you a `ToolResult` whose `status_code` is what the
**upstream** API said. Frege answering 200 while the broker answers 403 is an
ordinary day, and squashing the two would hide which side refused.

```rust,no_run
# async fn run(frege: frege::Client) -> Result<(), frege::Error> {
let result = frege.invoke(3, "list_orders").as_customer(4711).send().await?;

if result.is_success() {
    let orders = result.json().expect("the broker sends JSON");
    println!("{orders:#}");
} else {
    eprintln!("the broker said {}: {}", result.status_code, result.body);
}
# Ok(())
# }
```

`result.body` is the raw text, always. `result.json()` is that text parsed, when
it parses — Frege returns the upstream body as a JSON *string*, since an upstream
is free to answer with CSV or nothing at all, so `None` means "not JSON", never
"the call failed". It is parsed on first use and cached, so reading only the text
costs nothing. `result.json_as::<T>()` deserializes into a type of your own, and
`result.error_for_upstream_status()` turns a non-2xx upstream into an `Err` when
that is what you want.

A `null` or empty body — what a 204 upstream produces — is an ordinary answer,
not a decode error: you still get the status code that arrived.

## Errors

```rust,no_run
# async fn run(frege: frege::Client) -> Result<(), Box<dyn std::error::Error>> {
match frege.invoke(3, "place_order").arg("symbol", "AAPL").send().await {
    Ok(result) => println!("upstream: {}", result.status_code),
    Err(frege::Error::Api(api)) => {
        eprintln!("frege refused it: {} {}", api.status, api.code);
        eprintln!("request id: {:?}", api.request_id);  // support asks for this
        for (field, problem) in &api.fields {           // on a 422
            eprintln!("  {field}: {problem}");
        }
    }
    Err(err) => eprintln!("{err}"),
}
# Ok(())
# }
```

| Variant | Means |
|---|---|
| `Error::Transport` | no answer at all: DNS, connect, TLS, timeout |
| `Error::Api` | Frege refused the call — status, code, message, `request_id`, per-field problems |
| `Error::Upstream` | the tool ran and the third party answered non-2xx (opt-in, see above) |
| `Error::Encode` / `Error::InvalidArguments` | the arguments could not be sent |
| `Error::Decode` | the response was not the shape this SDK expects |
| `Error::TaskTimeout` | a `wait_for_task` gave up; the task is still running |
| `Error::DeadlineExceeded` | the call outlived `total_timeout`, retries included |
| `Error::Token` / `Error::Config` | your token source failed, or the client is misconfigured |

`err.status()`, `err.request_id()`, `err.retry_after()` and `err.is_auth()` are
shortcuts into `Error::Api` **only** — they answer `None`/`false` for every other
variant, by design. In particular `is_auth()` is false for an upstream 401: that
is the third party rejecting your customer's credential, not Frege rejecting
yours, and the two are never flattened. Read the upstream's own status from
`err.upstream()`.

## Discovering a project's tools

```rust,no_run
# async fn run(frege: frege::Client) -> Result<(), frege::Error> {
for op in frege.list_operations(3).await? {
    println!("{:<28} {} {} — {}", op.tool_name, op.method, op.path, op.summary);
    // op.input_schema is the JSON Schema for its arguments.
}
# Ok(())
# }
```

`list_operations` returns every tool, reading past the first page when a spec is
big enough to need it, so nothing comes back silently truncated. For a large
spec you would rather walk yourself, `list_operations_page(project_id, limit,
offset)` gives one window in the spec's own stable order; the endpoint reports no
total, so read on until a page comes back shorter than `limit`.

## Long-running calls

Some tools outlive an HTTP request — a report, a transfer. `send_as_task` hands
the work to Frege and returns a handle immediately.

```rust,no_run
# use std::time::Duration;
# async fn run(frege: frege::Client) -> Result<(), frege::Error> {
let started = frege.invoke(3, "generate_statement").send_as_task().await?;

let done = frege
    .wait_for_task(3, &started.task_id, Duration::from_secs(120))
    .await?;

if let Some(result) = done.tool_result()? {
    println!("upstream answered {}", result.status_code);
}
# Ok(())
# }
```

`wait_for_task` honours the server's own `poll_interval_ms` and returns as soon
as the task stops moving — terminal, or `input_required`, which is blocked on a
human. On timeout the task keeps running: `cancel_task` asks it to stop, which
records the intent rather than killing anything mid-flight, so an upstream write
already in progress is never left half-done. `list_tasks` shows recent ones.

Task status is one of `working`, `input_required`, `completed`, `cancelled`,
`failed`; a status this crate does not recognise arrives as `TaskStatus::Other`
rather than failing the response.

## Configuration

```rust,no_run
# use std::time::Duration;
# fn main() -> Result<(), frege::Error> {
let frege = frege::Client::builder()
    .api_key("frege_sk_…")
    .base_url(frege::DEV_BASE_URL)                 // default: https://frege.io
    .timeout(Duration::from_secs(10))              // one attempt; default 30s
    .total_timeout(Duration::from_secs(20))        // the whole call, retries included
    .retry(frege::RetryPolicy::default().max_retries(4))
    .user_agent("acme-trading-bot/2.1")            // prefixes the SDK's own
    .build()?;
# Ok(())
# }
```

`timeout` bounds **one attempt**, so a retried `GET` can cost it several times
over — with the defaults, up to about 90 seconds. `total_timeout` is the bound a
caller inside a request handler actually wants: it covers every attempt and every
backoff, and failing it gives `Error::DeadlineExceeded`. It is off by default.

| Environment | Base URL |
|---|---|
| Production | `https://frege.io` (`PRODUCTION_BASE_URL`, the default) |
| Dev | `https://frege.uz` (`DEV_BASE_URL`) |

`http_client` takes a preconfigured `frege::reqwest::Client` if you need proxies,
custom roots or your own connection pool — build it from the re-export, not from
your own `reqwest` dependency. `Client` is cheap to clone — clones share the
connection pool — so build one per process.

### What gets retried

Idempotent `GET`s are retried on 429 and 5xx with exponential backoff and equal
jitter, honouring `Retry-After` (delta-seconds). The header can only *raise* the
wait, never lower it, so a `Retry-After: 0` from an overloaded gateway cannot
turn a fleet of clients into a synchronised stampede. A pause longer than a
minute is handed back to you as an error instead of slept through — read it from
`err.retry_after()` and schedule the work. Connect failures and timeouts on a
`GET` are retried too.

Invoking a tool is **never** retried, and neither is cancelling a task. An
invoke spends a real credential against a real API and may move money; repeating
one because a gateway hiccuped could place the same order twice. `RetryPolicy`
tunes the `GET` behaviour or switches it off with `RetryPolicy::none()`.

### Cargo features

| Feature | Default | What it does |
|---|---|---|
| `rustls` | yes | TLS through rustls with reqwest's own crypto provider and the platform certificate store |
| `rustls-no-provider` | no | the same, for callers who install their own rustls `CryptoProvider` |

No OpenSSL anywhere in the tree. Build with neither feature and the client has
no TLS at all, so `https` requests will fail at runtime.

## Supported Rust versions

Rust 1.88 and newer. CI runs the test suite on stable, beta and 1.88.

## When you want an agent, not a script

This crate is the deterministic path: your code picks the tool. If you want a
model to pick and chain tools instead, a Frege project is already an MCP server —
point an MCP client at `https://frege.io/mcp/{org}/{project}`. That door takes a
different token (an MCP-audience OAuth token, not this one).

## Development

```sh
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

Tests run against a mocked HTTP layer ([wiremock](https://docs.rs/wiremock)) and
need no network and no credentials.

## License

MIT. See [LICENSE](LICENSE).
