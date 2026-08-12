# Changelog

All notable changes to this crate are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this crate follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-08-13

First release.

### Added

- `Client` and `ClientBuilder`: base URL, per-attempt `timeout`, whole-call
  `total_timeout`, retry policy, custom `reqwest::Client`, `User-Agent` prefix.
- `TokenSource` with `StaticToken`, so a project API key (`frege_sk_…`) is a
  one-liner and a rotating credential is a small `impl`. An `Arc<T>` of a source
  is a source too.
- `Client::invoke` with an `InvokeBuilder`: per-argument or bulk arguments,
  `as_customer` to run a tool with one connected end-customer's own upstream
  credential, `send` and `send_as_task`. The builder owns its client handle, so
  the call it produces is `'static` and one per customer can be spawned at once.
- `ToolResult`, which keeps the upstream's status and body apart from Frege's
  own, and parses the JSON-string body on demand in `ToolResult::json()`. Every
  field decodes leniently: a `null` body or status from a 204 upstream is an
  ordinary answer, not a decode error.
- `Client::list_operations`, which reads past the first page so a large spec is
  never silently truncated, and `list_operations_page` for walking it yourself.
- Tasks: `list_tasks`, `get_task`, `cancel_task`, and `wait_for_task`, which
  honours the server's `poll_interval_ms` and stops on `input_required`.
- `Error` distinguishing transport failures, Frege's own refusals (with status,
  code, `request_id`, per-field problems and `retry_after`), a non-2xx from the
  upstream, and a call that outlived `total_timeout`.
- `RetryPolicy`: exponential backoff with equal jitter on idempotent `GET`s
  only, honouring `Retry-After` — which can raise the wait but never lower it,
  so `Retry-After: 0` cannot collapse the backoff. Tool invocations and task
  cancels are never retried.
- `Serialize` on `Operation`, `ToolResult`, `Task`, `TaskError` and `TaskStatus`,
  so a result can go straight into your own API response or cache.
- `Debug` that redacts: the token, the tool arguments, the upstream body, and the
  query string of the upstream URL.

[Unreleased]: https://github.com/MultiAI-Labs/frege-rust/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/MultiAI-Labs/frege-rust/releases/tag/v0.1.0
