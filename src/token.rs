//! Where the bearer token comes from.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

use crate::error::BoxError;

/// Supplies the bearer token for each request.
///
/// The client calls [`token`](TokenSource::token) once per attempt, so a source
/// backed by a rotating credential can hand back a fresh value without the
/// client knowing anything about how it rotates. Implementations should cache:
/// this is on the hot path of every call.
///
/// The `async_trait` attribute this trait is written with is re-exported as
/// [`frege::async_trait`](crate::async_trait), so implementing it needs no
/// second dependency and no version to keep in step.
///
/// ```
/// use frege::{async_trait, BoxError, TokenSource};
///
/// /// Reads the key from the environment on every call, so a restarted
/// /// secret-manager sidecar is picked up without a redeploy.
/// struct EnvToken;
///
/// #[async_trait]
/// impl TokenSource for EnvToken {
///     async fn token(&self) -> Result<String, BoxError> {
///         Ok(std::env::var("FREGE_API_KEY")?)
///     }
/// }
/// ```
///
/// An `Arc` of a source is a source too, so a token client you already share
/// with a background refresh task can be handed over as it is:
///
/// ```
/// # use std::sync::Arc;
/// # use frege::{async_trait, BoxError, TokenSource};
/// # struct VaultToken;
/// # #[async_trait]
/// # impl TokenSource for VaultToken {
/// #     async fn token(&self) -> Result<String, BoxError> { Ok("frege_sk_…".to_owned()) }
/// # }
/// # fn run(shared: Arc<VaultToken>) -> Result<(), frege::Error> {
/// let frege = frege::Client::builder().token_source(shared).build()?;
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait TokenSource: Send + Sync + 'static {
    /// Produce the token to send in the `Authorization` header.
    async fn token(&self) -> Result<String, BoxError>;
}

/// A shared source is a source. Covers `Arc<dyn TokenSource>` too, so a caller
/// who already type-erased theirs does not have to wrap it again.
#[async_trait]
impl<T: TokenSource + ?Sized> TokenSource for Arc<T> {
    async fn token(&self) -> Result<String, BoxError> {
        (**self).token().await
    }
}

/// A fixed token, which is what a project API key (`frege_sk_…`) is.
#[derive(Clone)]
pub struct StaticToken(String);

impl StaticToken {
    /// Wrap a token that never changes.
    pub fn new(token: impl Into<String>) -> Self {
        StaticToken(token.into())
    }
}

#[async_trait]
impl TokenSource for StaticToken {
    async fn token(&self) -> Result<String, BoxError> {
        if self.0.is_empty() {
            return Err("frege: the API token is empty".into());
        }
        Ok(self.0.clone())
    }
}

// Hand-written so a token never reaches a log through a `{:?}` on a config
// struct that happens to hold one.
impl fmt::Debug for StaticToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StaticToken").field(&"<redacted>").finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_the_token() {
        let printed = format!("{:?}", StaticToken::new("frege_sk_supersecret"));
        assert!(!printed.contains("supersecret"), "leaked: {printed}");
    }

    #[tokio::test]
    async fn an_empty_token_is_refused() {
        assert!(StaticToken::new("").token().await.is_err());
    }

    #[tokio::test]
    async fn a_shared_source_is_a_source() {
        let shared = Arc::new(StaticToken::new("frege_sk_shared"));
        assert_eq!(shared.token().await.expect("token"), "frege_sk_shared");

        let erased: Arc<dyn TokenSource> = shared;
        assert_eq!(erased.token().await.expect("token"), "frege_sk_shared");
    }
}
