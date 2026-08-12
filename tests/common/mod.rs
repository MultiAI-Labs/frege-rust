//! Shared setup for the integration tests.
//!
//! Each test binary uses part of this, so the unused half would otherwise trip
//! `dead_code` in the others.
#![allow(dead_code)]

use std::time::Duration;

use frege::{Client, RetryPolicy};
use wiremock::MockServer;

pub const API_KEY: &str = "frege_sk_test_key";
pub const PROJECT_ID: i64 = 3;

/// A client pointed at the mock server, with backoffs short enough that a retry
/// test finishes in milliseconds.
pub fn client(server: &MockServer) -> Client {
    client_with(server, RetryPolicy::default())
}

pub fn client_with(server: &MockServer, retry: RetryPolicy) -> Client {
    client_with_backoff(
        server,
        retry,
        Duration::from_millis(1),
        Duration::from_millis(5),
    )
}

/// The same, for a test that has to measure how long a backoff actually lasted.
pub fn client_with_backoff(
    server: &MockServer,
    retry: RetryPolicy,
    initial_backoff: Duration,
    max_backoff: Duration,
) -> Client {
    Client::builder()
        .api_key(API_KEY)
        .base_url(server.uri())
        .timeout(Duration::from_secs(5))
        .retry(
            retry
                .initial_backoff(initial_backoff)
                .max_backoff(max_backoff),
        )
        .build()
        .expect("client builds")
}

/// How many requests the mock server saw.
pub async fn request_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("the mock server records requests")
        .len()
}
