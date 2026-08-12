//! When and how a request is tried again.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::StatusCode;

/// A `Retry-After` longer than this is treated as "come back later", not as
/// something to sleep through: holding a caller's task for minutes is worse
/// than handing them the error and letting them decide.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// How the client backs off when Frege is busy or briefly broken.
///
/// Only idempotent `GET`s are ever retried. Running a tool spends a real
/// credential against a real API and can move money, so an `invoke` — and a
/// task cancel, which is a write too — is sent exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    max_retries: u32,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 2,
            initial_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(5),
        }
    }
}

impl RetryPolicy {
    /// Never retry anything.
    pub const fn none() -> Self {
        RetryPolicy {
            max_retries: 0,
            initial_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(5),
        }
    }

    /// How many extra attempts a retryable request gets (default 2).
    #[must_use]
    pub const fn max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    /// The first backoff, doubled on each further attempt (default 200ms).
    #[must_use]
    pub const fn initial_backoff(mut self, backoff: Duration) -> Self {
        self.initial_backoff = backoff;
        self
    }

    /// The ceiling on a single backoff (default 5s).
    #[must_use]
    pub const fn max_backoff(mut self, backoff: Duration) -> Self {
        self.max_backoff = backoff;
        self
    }

    pub(crate) const fn attempts_left(&self, attempt: u32) -> bool {
        attempt < self.max_retries
    }

    /// Equal jitter: half the exponential window, plus a random slice of the
    /// other half, so a crowd of clients that failed together does not come
    /// back together.
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
        let window = self
            .initial_backoff
            .checked_mul(factor)
            .unwrap_or(self.max_backoff)
            .min(self.max_backoff);

        let half = window / 2;
        let spread = (half.as_nanos() as u64).saturating_mul(jitter_permille()) / 1_000;
        half + Duration::from_nanos(spread)
    }
}

/// A value in `0..=1000`, used as a fraction of the jitter window.
///
/// Backoff jitter does not need a real RNG, and an SDK this thin should not
/// carry one. The clock alone would not do, though: the case that matters most
/// is a dozen tasks *inside one process* hitting the same 429 in the same
/// instant, and on a platform with a coarse `SystemTime` they would all read the
/// same timestamp and pick the same jitter. A per-process counter separates them
/// even when the clock cannot.
fn jitter_permille() -> u64 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_nanos() as u64)
        .unwrap_or(0);
    let ticket = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    mix(nanos ^ mix(ticket)) % 1_001
}

/// splitmix64's finalizer: cheap, and it spreads the low-entropy low bits of a
/// timestamp across the whole word.
fn mix(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Whether a status is worth trying again on an idempotent request.
pub(crate) fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Whether a failure that produced no response is worth trying again.
pub(crate) fn is_retryable_transport(err: &reqwest::Error) -> bool {
    // A connect failure and a client-side timeout both mean the request may
    // never have been seen. Anything else (a bad URL, a body that could not be
    // written) will fail the same way next time.
    err.is_connect() || err.is_timeout()
}

/// The server's own instruction on when to come back.
///
/// Only the delta-seconds form is understood. The HTTP-date form would need a
/// date parser, and Frege does not send one; an unparsable value falls back to
/// the normal backoff.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let seconds: u64 = raw.trim().parse().ok()?;
    Some(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_is_capped() {
        let policy = RetryPolicy::default()
            .initial_backoff(Duration::from_millis(100))
            .max_backoff(Duration::from_millis(400));

        // Each window is [half, full] of the exponential step.
        assert!(
            (Duration::from_millis(50)..=Duration::from_millis(100)).contains(&policy.backoff(0))
        );
        assert!(
            (Duration::from_millis(100)..=Duration::from_millis(200)).contains(&policy.backoff(1))
        );
        assert!(
            (Duration::from_millis(200)..=Duration::from_millis(400)).contains(&policy.backoff(9))
        );
    }

    /// The point of the jitter: two callers backing off at the same instant must
    /// not wake at the same instant. Anything clock-only fails this on a
    /// platform whose `SystemTime` is coarse.
    #[test]
    fn jitter_separates_backoffs_taken_in_the_same_instant() {
        let policy = RetryPolicy::default().initial_backoff(Duration::from_millis(1000));
        let waits: std::collections::BTreeSet<_> = (0..32).map(|_| policy.backoff(0)).collect();
        assert!(waits.len() > 1, "every backoff was identical: {waits:?}");
    }

    #[test]
    fn only_429_and_5xx_are_retryable() {
        assert!(is_retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_status(StatusCode::BAD_GATEWAY));
        assert!(!is_retryable_status(StatusCode::UNAUTHORIZED));
        assert!(!is_retryable_status(StatusCode::UNPROCESSABLE_ENTITY));
        assert!(!is_retryable_status(StatusCode::NOT_FOUND));
    }

    #[test]
    fn retry_after_reads_seconds_only() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "3".parse().expect("header value"));
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(3)));

        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT"
                .parse()
                .expect("header value"),
        );
        assert_eq!(retry_after(&headers), None);
    }
}
