//! Why a document embedding failed, in terms a caller can act on.

use serde::Serialize;

use crate::error::YorishiroError;
use crate::services::embedding::openai::{ProviderRejection, ProviderVectorWidth, RejectionKind};

/// The stored value of `entity_entities.embedding_result_error`; a failure recorded before reasons were kept has none and reads as `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingFailure {
    /// The document is longer than the model accepts; the provider will refuse it every time until the document or the model's limit changes.
    ContextLengthExceeded,
    /// The provider asked to be retried later and the job ran out of attempts.
    RateLimited,
    /// The provider could not be reached or failed on its side.
    ProviderUnavailable,
    /// The provider refused the request for a reason other than length.
    ProviderRejected,
    /// The vector the provider returned does not fit the workspace's model or dimensions.
    DimensionMismatch,
    Unknown,
}

impl EmbeddingFailure {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContextLengthExceeded => "context_length_exceeded",
            Self::RateLimited => "rate_limited",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::ProviderRejected => "provider_rejected",
            Self::DimensionMismatch => "dimension_mismatch",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub fn from_stored(value: Option<&str>) -> Self {
        match value {
            Some("context_length_exceeded") => Self::ContextLengthExceeded,
            Some("rate_limited") => Self::RateLimited,
            Some("provider_unavailable") => Self::ProviderUnavailable,
            Some("provider_rejected") => Self::ProviderRejected,
            Some("dimension_mismatch") => Self::DimensionMismatch,
            _ => Self::Unknown,
        }
    }

    /// Whether running the same text again can succeed without a change by the user.
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::ProviderUnavailable | Self::Unknown
        )
    }

    /// A fixed explanation and the next step; it never repeats the document or the provider's reply.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ContextLengthExceeded => {
                "The document is longer than the embedding model accepts. Shorten or split it, or use a model with a longer context."
            }
            Self::RateLimited => "The embedding provider's rate limit was reached. Retry later.",
            Self::ProviderUnavailable => {
                "The embedding provider could not be reached. Check its settings, then retry."
            }
            Self::ProviderRejected => {
                "The embedding provider refused the request. Check the workspace's embedding provider settings."
            }
            Self::DimensionMismatch => {
                "The provider's vector does not match the workspace's embedding model or dimensions. Check the provider settings."
            }
            Self::Unknown => {
                "The reason was not recorded. Retry; if it fails again the reason will be kept."
            }
        }
    }

    #[must_use]
    pub fn classify(error: &YorishiroError) -> Self {
        match error {
            YorishiroError::ProviderBusy { .. } => Self::RateLimited,
            YorishiroError::ProviderUnreachable { .. }
            | YorishiroError::BackendUnavailable { .. } => Self::ProviderUnavailable,
            YorishiroError::ValidationFailed { .. } => Self::DimensionMismatch,
            YorishiroError::Internal(source) => {
                source.downcast_ref::<ProviderRejection>().map_or_else(
                    || {
                        source
                            .downcast_ref::<ProviderVectorWidth>()
                            .map_or(Self::Unknown, |_| Self::DimensionMismatch)
                    },
                    |rejection| match rejection.kind {
                        RejectionKind::InputTooLong => Self::ContextLengthExceeded,
                        RejectionKind::ServerError => Self::ProviderUnavailable,
                        RejectionKind::Refused => Self::ProviderRejected,
                    },
                )
            }
            _ => Self::Unknown,
        }
    }
}
