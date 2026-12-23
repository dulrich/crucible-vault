//! Provider error type.

use crate::failure::{Failure, FailureKind};

/// Every failure a provider call can surface. Messages carry no prompt, note or response-body
/// text (a non-2xx body goes to `tracing::debug!` only).
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("providers config: {0}")]
    Config(String),
    #[error("secret: {0}")]
    Secret(String),
    #[error("{api} returned HTTP {status}")]
    Http { api: &'static str, status: u16 },
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("{0}")]
    Malformed(String),
    #[error("provider kind {kind} cannot {capability}")]
    Unsupported {
        kind: &'static str,
        capability: &'static str,
    },
    #[error("cli provider: {0}")]
    Cli(String),
    /// A CLI provider ran past its `timeout_seconds` and was killed.
    #[error("cli provider: {command} timed out after {ms}ms")]
    CliTimeout { command: String, ms: u128 },
    #[error("request task failed: {0}")]
    Task(String),
}

impl ProviderError {
    /// The typed failure (B8). Transport: connect → `Connect`, timeout → `Timeout`, any other
    /// transport error → `Server`. HTTP: [`FailureKind::of_status`]. A secret error is `Auth`;
    /// config/decode/capability errors are `Permanent`. Provider calls carry no `retry_after`
    /// (the step's provider defer applies).
    #[must_use]
    pub fn failure(&self) -> Failure {
        let kind = match self {
            ProviderError::Transport(t) if t.is_connect() => FailureKind::Connect,
            ProviderError::Transport(t) if t.is_timeout() => FailureKind::Timeout,
            ProviderError::Transport(_) => FailureKind::Server,
            ProviderError::Http { status, .. } => FailureKind::of_status(*status),
            ProviderError::CliTimeout { .. } => FailureKind::Timeout,
            ProviderError::Secret(_) => FailureKind::Auth,
            ProviderError::Config(_)
            | ProviderError::Malformed(_)
            | ProviderError::Unsupported { .. }
            | ProviderError::Cli(_)
            | ProviderError::Task(_) => FailureKind::Permanent,
        };
        Failure::new(kind)
    }

    /// Whether a model with several `wire_ids` tries the next id after this error. Not
    /// [`crate::FailureKind::is_retryable`]: a 401 or 403 is the login's fault, and a request
    /// timeout or another transport error may already have been processed. The one rule for a
    /// connect timeout: it counts as a connect error, because nothing was sent and it costs at
    /// most [`crate::manager::CONNECT_TIMEOUT`].
    #[must_use]
    pub fn goes_to_next_wire_id(&self) -> bool {
        match self {
            ProviderError::Transport(t) => t.is_connect(),
            ProviderError::Http { status, .. } => matches!(status, 401 | 403 | 429 | 500..=599),
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, ProviderError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_login_and_server_failures_go_to_the_next_wire_id() {
        let http = |status| ProviderError::Http { api: "x", status };
        for status in [401, 403, 429, 500, 503, 599] {
            assert!(http(status).goes_to_next_wire_id(), "{status}");
        }
        for status in [200, 400, 402, 404, 408, 422, 600] {
            assert!(!http(status).goes_to_next_wire_id(), "{status}");
        }
        for e in [
            ProviderError::Config("c".into()),
            ProviderError::Secret("s".into()),
            ProviderError::Malformed("m".into()),
            ProviderError::Task("t".into()),
        ] {
            assert!(!e.goes_to_next_wire_id(), "{e}");
        }
        // A port that was just free: the connection is refused.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let refused = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(ProviderError::from(refused).goes_to_next_wire_id());
    }
}
