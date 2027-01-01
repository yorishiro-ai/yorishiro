//! Embedding provider for any OpenAI-compatible HTTP endpoint, with retry handling and redaction of its API key.

use std::time::Duration;

use loco_rs::prelude::async_trait;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use super::{EmbedKind, EmbeddingProvider};
use crate::error::{ResultExt, YorishiroError};

const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(5);
const MAX_RETRY_AFTER_SECONDS: u64 = 60;
/// Enough of a rejected request's body to name the provider's reason without logging a whole page.
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;

#[derive(Clone)]
pub struct OpenAiCompatibleConfig {
    /// Example: `http://localhost:11434`
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub dimensions: usize,
    /// Some OpenAI-compatible implementations (vLLM, Ollama, LM Studio) don't recognize the `dimensions` parameter, so callers can explicitly choose whether to include it.
    pub send_dimensions_param: bool,
    pub query_instruction: String,
    pub document_prefix: String,
}

pub struct OpenAiCompatibleProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    dimensions: usize,
    send_dimensions_param: bool,
    query_instruction: String,
    document_prefix: String,
}

impl OpenAiCompatibleProvider {
    /// Builds the provider around its own HTTP client with the documented default deadlines, for callers without deployment settings (tests, tools).
    #[must_use]
    pub fn new(config: OpenAiCompatibleConfig) -> Self {
        Self::with_timeouts(config, crate::data::settings::HttpTimeouts::default())
    }

    pub(crate) fn with_timeouts(
        config: OpenAiCompatibleConfig,
        timeouts: crate::data::settings::HttpTimeouts,
    ) -> Self {
        Self::with_client(
            config,
            shared_client(Duration::from_secs(timeouts.embedding_request_seconds)),
        )
    }

    #[must_use]
    pub fn with_client(config: OpenAiCompatibleConfig, client: reqwest::Client) -> Self {
        Self {
            client,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            api_key: config.api_key,
            model: config.model,
            dimensions: config.dimensions,
            send_dimensions_param: config.send_dimensions_param,
            query_instruction: config.query_instruction,
            document_prefix: config.document_prefix,
        }
    }
}

/// The largest provider response read into memory: a batch of full-size vectors or a chat answer is a few megabytes, so this only stops a runaway body.
pub(crate) const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Reads a body in chunks and fails once it passes `limit`, since `bytes()` would buffer whatever the provider sends.
pub(crate) async fn read_capped(
    mut response: reqwest::Response,
    limit: usize,
    api_key: &str,
) -> Result<Vec<u8>, YorishiroError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| YorishiroError::Internal(redact(&err.to_string(), api_key).into()))?
    {
        if body.len() + chunk.len() > limit {
            return Err(YorishiroError::Internal(
                "provider response is too large".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// One client per timeout for the process, so a workspace's own provider reuses connections and the TLS configuration instead of building both for every job.
/// Redirects are not followed: a workspace sets its provider's `base_url` freely and each request carries that workspace's bearer key, so following one would re-send the key to a host nobody configured.
/// This does not make the destination safe: `base_url` itself is still unrestricted, which is a policy question about what a tenant may point the server at.
pub(crate) fn shared_client(timeout: Duration) -> reqwest::Client {
    static CLIENTS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<Duration, reqwest::Client>>,
    > = std::sync::LazyLock::new(Default::default);
    CLIENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(timeout)
        .or_insert_with(|| {
            reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client configuration is static and always valid")
        })
        .clone()
}

#[derive(Serialize)]
struct EmbeddingsRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(Deserialize)]
struct EmbeddingsResponse {
    data: Vec<EmbeddingDatum>,
}

#[derive(Deserialize)]
struct EmbeddingDatum {
    index: usize,
    embedding: Vec<f32>,
}

#[async_trait]
impl EmbeddingProvider for OpenAiCompatibleProvider {
    fn vector_source(&self) -> super::VectorSource {
        super::VectorSource::deployment(Some(&self.base_url))
    }

    fn document_prefix(&self) -> &str {
        &self.document_prefix
    }

    async fn embed_as(&self, kind: EmbedKind, text: &str) -> Result<Vec<f32>, YorishiroError> {
        let prefix = match kind {
            EmbedKind::Query => &self.query_instruction,
            EmbedKind::Document => &self.document_prefix,
        };
        self.embed(&format!("{prefix}{text}")).await
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn model_name(&self) -> String {
        self.model.clone()
    }

    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, YorishiroError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let response = self
            .client
            .post(format!("{}/embeddings", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&EmbeddingsRequest {
                model: &self.model,
                input: texts,
                dimensions: self.send_dimensions_param.then_some(self.dimensions),
            })
            .send()
            .await
            .map_err(|err| {
                tracing::warn!(provider_host = self.host(), model = %self.model, "embedding provider is unreachable");
                YorishiroError::ProviderUnreachable {
                    url: self.base_url.clone(),
                    message: redact(&err.to_string(), &self.api_key),
                }
            })?;

        let status = response.status();
        if !status.is_success() {
            // A provider saying "too many requests" or "temporarily unavailable" is saying to come back, different from a request it will never accept.
            // Told apart here so the caller can wait instead of dropping the work.
            let retry = retry_after(status.as_u16(), response.headers());
            // Read the body only for the log: the provider's reason (for example, an input that is too long) is not otherwise visible.
            let detail = read_capped(response, MAX_ERROR_BODY_BYTES, &self.api_key)
                .await
                .map_or_default(|body| redact(&String::from_utf8_lossy(&body), &self.api_key));
            tracing::warn!(provider_host = self.host(), model = %self.model, status = status.as_u16(), detail = %detail, "embedding provider rejected a request");
            if let Some(after) = retry {
                return Err(YorishiroError::ProviderBusy {
                    message: format!("embedding provider returned HTTP {status}"),
                    retry_after: after,
                });
            }
            return Err(YorishiroError::Internal(
                ProviderRejection {
                    message: format!("embedding provider returned HTTP {status}"),
                    kind: RejectionKind::of(status.as_u16(), &detail),
                }
                .into(),
            ));
        }

        let body = read_capped(response, MAX_RESPONSE_BYTES, &self.api_key).await?;
        let mut parsed: EmbeddingsResponse = serde_json::from_slice(&body).internal()?;

        parsed.data.sort_unstable_by_key(|datum| datum.index);
        if parsed
            .data
            .iter()
            .enumerate()
            .any(|(index, datum)| datum.index != index)
        {
            return Err(YorishiroError::Internal(
                "embedding provider returned invalid vector indices".into(),
            ));
        }

        let vectors: Vec<Vec<f32>> = parsed.data.into_iter().map(|d| d.embedding).collect();

        if vectors.len() != texts.len() {
            return Err(YorishiroError::Internal(
                format!(
                    "embedding provider returned {} vectors for {} inputs",
                    vectors.len(),
                    texts.len()
                )
                .into(),
            ));
        }

        for vector in &vectors {
            if vector.len() != self.dimensions {
                return Err(YorishiroError::Internal(
                    ProviderVectorWidth {
                        got: vector.len(),
                        expected: self.dimensions,
                    }
                    .into(),
                ));
            }
        }

        Ok(vectors)
    }
}

/// What a refused request says about trying again, decided once where the status and reason are in hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RejectionKind {
    /// The input is longer than the model accepts, so the same text fails every time.
    InputTooLong,
    /// The provider failed on its side (5xx other than the "come back later" 503, or a request timeout), so the same text can succeed once it recovers.
    ServerError,
    /// The provider refused the request itself, so it fails the same way until a setting or the input changes.
    Refused,
}

impl RejectionKind {
    fn of(status: u16, detail: &str) -> Self {
        let transient = status == 408 || status >= 500;
        if status == 413 || names_length_limit(detail) {
            Self::InputTooLong
        } else if transient {
            // "context deadline exceeded" is a timeout, not a length limit, so a loose match on the words must not beat the status.
            Self::ServerError
        } else if mentions_context_exceeded(detail) {
            Self::InputTooLong
        } else {
            Self::Refused
        }
    }
}

/// A request the provider refused, kept as a typed source so a worker can classify the failure without parsing its text.
#[derive(Debug)]
pub(crate) struct ProviderRejection {
    message: String,
    pub(crate) kind: RejectionKind,
}

impl std::fmt::Display for ProviderRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderRejection {}

/// A vector whose length differs from the dimensions the provider was configured with.
#[derive(Debug)]
pub(crate) struct ProviderVectorWidth {
    got: usize,
    expected: usize,
}

impl std::fmt::Display for ProviderVectorWidth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "embedding provider returned a vector of length {} but expected {}",
            self.got, self.expected
        )
    }
}

impl std::error::Error for ProviderVectorWidth {}

/// Wording that only a length refusal uses, so it counts whatever the status.
/// Providers word this differently, so each wording seen in practice is listed.
fn names_length_limit(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("context_length_exceeded")
        || detail.contains("exceed_context_size")
        || detail.contains("maximum context length")
        || detail.contains("input is too long")
}

/// A looser reading for a refusal that is not a server failure: the reason names a context that was exceeded.
fn mentions_context_exceeded(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("context") && detail.contains("exceed")
}

impl OpenAiCompatibleProvider {
    fn host(&self) -> String {
        reqwest::Url::parse(&self.base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

pub(crate) fn redact(message: &str, secret: &str) -> String {
    if secret.is_empty() {
        message.to_owned()
    } else {
        message.replace(secret, "[redacted]")
    }
}

/// 429 and 503 are the two the providers use for "later"; everything else is a request that will fail again the same way.
/// `Retry-After` is honoured when the provider sends it; a default stands in when it does not.
pub(crate) fn retry_after(status: u16, headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if status != StatusCode::TOO_MANY_REQUESTS.as_u16()
        && status != StatusCode::SERVICE_UNAVAILABLE.as_u16()
    {
        return None;
    }
    let from_header = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECONDS)));
    Some(from_header.unwrap_or(DEFAULT_RETRY_AFTER))
}
