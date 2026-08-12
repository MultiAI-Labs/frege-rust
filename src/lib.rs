//! A Rust client for the [Frege](https://frege.io) API.
//!
//! Frege turns a business's OpenAPI spec into callable tools and runs them
//! against the upstream API with the right credential injected. This crate lets
//! ordinary code — a backend service, a cron job, a voice agent — call those
//! tools directly, with no AI model in the loop.
//!
//! ```no_run
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let frege = frege::Client::new(std::env::var("FREGE_API_KEY")?)?;
//!
//!     // 3 is the project id, from the dashboard URL.
//!     let profile = frege.invoke(3, "get_account_profile").send().await?;
//!
//!     println!("upstream answered {}", profile.status_code);
//!     println!("{}", profile.body);
//!     Ok(())
//! }
//! ```
//!
//! # Acting as one of your customers
//!
//! [`InvokeBuilder::as_customer`] runs the tool with **that customer's** stored
//! upstream credential instead of the project's own. One service, one project
//! key, acting for any customer who has connected their account:
//!
//! ```no_run
//! # async fn run(frege: frege::Client) -> Result<(), frege::Error> {
//! let orders = frege
//!     .invoke(3, "list_orders")
//!     .arg("status", "filled")
//!     .as_customer(4711)
//!     .send()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Two statuses, never flattened
//!
//! A successful call returns a [`ToolResult`] whose
//! [`status_code`](ToolResult::status_code) is what the *upstream* API said —
//! Frege answering 200 while the broker answers 403 is an ordinary day. Frege's
//! own refusals (unknown tool, bad argument, rejected token) arrive as
//! [`Error::Api`], which carries the `request_id` support will ask for.
//!
//! # What gets retried
//!
//! Idempotent `GET`s are retried on 429 and 5xx with exponential backoff and
//! jitter, honouring `Retry-After`. Invoking a tool is **never** retried
//! automatically: it spends a real credential against a real API and may move
//! money. See [`RetryPolicy`].
//!
//! # What you need on the runtime
//!
//! A Tokio runtime **with the time driver enabled**. `#[tokio::main]` and
//! `Runtime::new()` both give you one; a hand-built
//! `Builder::new_current_thread().enable_io()` does not, and the first backoff
//! or task poll on such a runtime panics inside Tokio instead of returning an
//! error. Use `enable_all()`, or add `enable_time()`.

#![deny(missing_docs)]
#![forbid(unsafe_code)]
#![warn(rust_2018_idioms, unreachable_pub)]

mod client;
mod error;
mod invoke;
mod models;
mod retry;
mod token;

pub use crate::client::{Client, ClientBuilder, DEV_BASE_URL, PRODUCTION_BASE_URL};
pub use crate::error::{ApiError, BoxError, Error, Result};
pub use crate::invoke::InvokeBuilder;
pub use crate::models::{Operation, Task, TaskError, TaskStatus, ToolResult};
pub use crate::retry::RetryPolicy;
pub use crate::token::{StaticToken, TokenSource};

/// Re-exported so callers can name argument and schema types, and build
/// argument literals, without depending on a matching `serde_json` version
/// themselves.
pub use serde_json::{json, Map, Value};

/// The attribute [`TokenSource`] is written with, re-exported so implementing it
/// needs no second dependency and no version to keep in step with this crate's.
pub use async_trait::async_trait;

/// The HTTP client underneath, re-exported because it is part of this crate's
/// public API: [`ClientBuilder::http_client`] takes a `reqwest::Client`,
/// [`Client::base_url`] hands back a `reqwest::Url`, and [`Error::Transport`]
/// carries a `reqwest::Error`.
///
/// Name those types through here — `frege::reqwest::Client` — rather than
/// through your own `reqwest` dependency. Two different major versions of
/// `reqwest` in one tree are two different types, and the mismatch is reported
/// as `expected reqwest::Client, found reqwest::Client`.
pub use reqwest;

/// The README's examples are compiled with the rest of the test suite, so the
/// front page cannot drift away from the API.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;
