//! Embedding provider trait and implementations.

pub mod local;
pub mod model_fetch;
pub mod openai;

pub(crate) const DEFAULT_EMBEDDING_DIMENSIONS: usize = 768;

/// One spelling per endpoint: the scheme and host ignore case, and a trailing slash does not matter.
/// Credentials and query strings are dropped, because a source is stored beside query results.
fn identity(url: &str) -> String {
    reqwest::Url::parse(url)
        .map_or_else(
            |_| url.to_owned(),
            |mut parsed| {
                // Both fail only for a URL without a host, which carries no credentials.
                let _ = parsed.set_username("");
                let _ = parsed.set_password(None);
                parsed.set_query(None);
                parsed.set_fragment(None);
                parsed.into()
            },
        )
        .trim_end_matches('/')
        .to_owned()
}

/// Which endpoint a provider's vectors come from: what to record with them, and which recorded values they compare with.
///
/// The deployment's own endpoint is recorded as nothing, so moving it does not by itself replace any vectors.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VectorSource {
    record: Option<String>,
    endpoint: Option<String>,
}

impl VectorSource {
    /// The deployment's provider; `endpoint` is `None` for one that runs in process.
    #[must_use]
    pub fn deployment(endpoint: Option<&str>) -> Self {
        Self {
            record: None,
            endpoint: endpoint.map(identity),
        }
    }

    /// An endpoint other than the deployment's configuration, which is still the deployment's source when both name one URL.
    #[must_use]
    pub fn endpoint(url: &str, deployment: Option<&str>) -> Self {
        let url = identity(url);
        let same = deployment.is_some_and(|other| identity(other) == url);
        Self {
            record: (!same).then(|| url.clone()),
            endpoint: Some(url),
        }
    }

    /// What to store beside the vectors.
    #[must_use]
    pub fn record(&self) -> Option<&str> {
        self.record.as_deref()
    }

    /// Whether vectors stored with `recorded` can be compared with this source's.
    #[must_use]
    pub fn accepts(&self, recorded: Option<&str>) -> bool {
        let recorded = recorded.map(identity);
        recorded == self.record || (recorded.is_some() && recorded == self.endpoint)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbeddingMetadata {
    pub source: VectorSource,
    pub model: String,
    pub dimensions: usize,
    pub document_prefix: String,
}

enum ResolvedProvider<'a> {
    Disabled,
    External { base_url: &'a str, model: &'a str },
    Local(&'static model_fetch::LocalModelDef),
}

fn resolve_provider(
    config: &crate::data::settings::Embedding,
) -> crate::error::BoxResult<ResolvedProvider<'_>> {
    use crate::data::settings::EmbeddingProvider as Provider;
    use crate::models::entity_embeddings::MAX_EMBEDDING_DIMENSIONS;

    if !(1..=MAX_EMBEDDING_DIMENSIONS).contains(&config.dimensions) {
        return Err(format!(
            "embedding dimensions must be between 1 and {MAX_EMBEDDING_DIMENSIONS}"
        )
        .into());
    }
    // A complete external endpoint takes precedence over the provider setting.
    if let (Some(base_url), Some(model)) = (config.base_url.as_deref(), config.model.as_deref()) {
        return Ok(ResolvedProvider::External { base_url, model });
    }
    match config.provider {
        Provider::None => Ok(ResolvedProvider::Disabled),
        Provider::Openai => Err("embedding provider openai requires base_url and model".into()),
        Provider::Local => local::resolve_local_model(config).map(ResolvedProvider::Local),
    }
}

pub fn deployment_embedding_metadata(
    settings: &crate::data::settings::Settings,
) -> crate::error::BoxResult<Option<EmbeddingMetadata>> {
    let config = &settings.embedding;
    Ok(match resolve_provider(config)? {
        ResolvedProvider::Disabled => None,
        ResolvedProvider::External { base_url, model } => Some(EmbeddingMetadata {
            source: VectorSource::deployment(Some(base_url)),
            model: model.to_owned(),
            dimensions: config.dimensions,
            document_prefix: config.document_prefix.clone(),
        }),
        ResolvedProvider::Local(def) => Some(EmbeddingMetadata {
            source: VectorSource::default(),
            model: def.id.to_owned(),
            dimensions: def.dimensions,
            document_prefix: def.document_prefix.to_owned(),
        }),
    })
}

pub use openai::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};

use loco_rs::prelude::async_trait;

use crate::error::YorishiroError;

/// Asymmetric models expect a search query to carry an instruction prefix that a stored document must not have.
///
/// Embedding both the same way costs nothing visible: the vectors are the right shape and normalize, the results are just worse.
/// Providers that need no such distinction ignore this.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    Query,
    Document,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingProviderAvailability {
    Enabled,
    Disabled,
}

pub(crate) fn estimate_tokens(text: &str) -> u32 {
    u32::try_from(text.len().div_ceil(4)).unwrap_or(u32::MAX)
}

/// Storage accepts any nonempty finite vector with the workspace's effective width.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Prefix affecting persisted document vectors, not query-only instructions.
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "provider implementations return prefixes borrowed from their configuration"
    )]
    fn document_prefix(&self) -> &str {
        ""
    }

    /// Where this provider's document vectors come from.
    fn vector_source(&self) -> VectorSource {
        VectorSource::default()
    }

    /// Generation captured when resolving a mutable workspace assignment.
    fn workspace_revision(&self) -> Option<i64> {
        None
    }

    /// Refuses publication, inside the publishing transaction, when the stored assignment this provider was built from no longer matches it.
    /// A provider built from none has nothing to check.
    async fn check_assignment(
        &self,
        _txn: &sea_orm::DatabaseTransaction,
        _workspace_id: uuid::Uuid,
    ) -> Result<(), YorishiroError> {
        Ok(())
    }

    fn availability(&self) -> EmbeddingProviderAvailability {
        EmbeddingProviderAvailability::Enabled
    }

    fn dimensions(&self) -> usize;

    /// Identifies the model this provider embeds with, for stamping onto a workspace at first successful embed.
    ///
    /// Each implementation names itself rather than a caller inferring it from configuration, so a caller that reads the deployed model regardless of which provider it actually got would record the wrong name.
    fn model_name(&self) -> String;

    /// How many tokens `text` costs this provider, for quota purposes.
    ///
    /// The default is a byte-length estimate, and deliberately so: a provider without a tokenizer in the process (an external API, where the model runs elsewhere) cannot count exactly, and loading one purely to meter would mean shipping a tokenizer to a deployment that chose not to run embeddings locally.
    ///
    /// Four bytes per token is the usual English rule of thumb and overestimates Japanese text, which suits a quota: overcharging throttles a heavy caller early, while undercharging lets it past the limit it was supposed to hit.
    fn count_tokens(&self, text: &str) -> u32 {
        estimate_tokens(text)
    }

    /// Must return vectors in the same order and count as the input.
    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, YorishiroError>;

    /// Embeds `text` knowing what it is for.
    ///
    /// The default ignores `kind` and delegates to [`Self::embed`], which is correct for every symmetric model.
    /// A provider whose model treats queries and documents differently overrides this.
    async fn embed_as(&self, kind: EmbedKind, text: &str) -> Result<Vec<f32>, YorishiroError> {
        let _ = kind;
        self.embed(text).await
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>, YorishiroError> {
        let batch = self.embed_batch(&[text]).await?;
        batch.into_iter().next().ok_or_else(|| {
            YorishiroError::Internal(
                "embedding provider returned no vectors for a single input".into(),
            )
        })
    }
}

/// Stands in when no embedding backend could be configured, so boot succeeds; search/recall simply error if invoked.
pub struct UnconfiguredEmbeddingProvider {
    dimensions: usize,
    /// The boot log says the same thing, but it scrolls away, and this error is what an operator keeps hitting afterwards.
    remedy: &'static str,
}

#[async_trait]
impl EmbeddingProvider for UnconfiguredEmbeddingProvider {
    fn availability(&self) -> EmbeddingProviderAvailability {
        EmbeddingProviderAvailability::Disabled
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn model_name(&self) -> String {
        "unconfigured".into()
    }

    async fn embed_batch(&self, _texts: &[&str]) -> Result<Vec<Vec<f32>>, YorishiroError> {
        Err(YorishiroError::ProviderUnreachable {
            url: String::new(),
            message: format!("no embedding provider is configured: {}", self.remedy),
        })
    }
}

/// Builds the provider selected by the same rules as deployment metadata.
pub async fn build_embedding_provider(
    settings: &crate::data::settings::Settings,
) -> crate::error::BoxResult<std::sync::Arc<dyn EmbeddingProvider>> {
    let config = &settings.embedding;
    let dimensions = config.dimensions;
    match resolve_provider(config)? {
        ResolvedProvider::External { base_url, model } => {
            let provider = OpenAiCompatibleProvider::with_timeouts(
                OpenAiCompatibleConfig {
                    base_url: base_url.to_owned(),
                    api_key: config.api_key.clone(),
                    model: model.to_owned(),
                    dimensions,
                    send_dimensions_param: config.send_dimensions_param,
                    query_instruction: config.query_instruction.clone(),
                    document_prefix: config.document_prefix.clone(),
                },
                settings.http_timeouts,
            );
            tracing::info!(provider = "openai", %base_url, %model, dimensions, "embedding provider configured");
            Ok(std::sync::Arc::new(provider))
        }
        ResolvedProvider::Disabled => {
            tracing::info!(
                "embedding provider explicitly disabled (YORISHIRO_EMBEDDING_PROVIDER=none)"
            );
            Ok(std::sync::Arc::new(UnconfiguredEmbeddingProvider {
                dimensions,
                remedy: "YORISHIRO_EMBEDDING_PROVIDER is set to \"none\"; unset it or set YORISHIRO_EMBEDDING_PROVIDER=local or YORISHIRO_EMBEDDING_BASE_URL/YORISHIRO_EMBEDDING_MODEL to enable embeddings",
            }))
        }
        ResolvedProvider::Local(def) => {
            local::build_local_provider(
                def,
                config.local_max_sequence_length.get(),
                &settings.http_timeouts,
            )
            .await
        }
    }
}
