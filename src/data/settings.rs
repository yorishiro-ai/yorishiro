//! The application's typed `settings` section and the operator-tunable defaults nested in it.

use serde::{Deserialize, Serialize};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::time::Duration;

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConsumerRole {
    #[default]
    Embedding,
    Jobs,
}

/// Deployment settings.
///
/// A list setting left empty accepts everything; a default that restricts is documented where it is declared.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Internal process role selected from the CLI worker target.
    #[serde(default)]
    pub(crate) consumer_role: ConsumerRole,
    /// Internal queue tags selected for this process by the CLI.
    #[serde(default)]
    served_worker_queues: Vec<String>,
    /// Deployment-declared worker target tags, not a live worker inventory.
    #[serde(default = "default_worker_targets")]
    pub worker_targets: Vec<String>,
    /// Time zone for API responses that render local timestamps.
    #[serde(
        default = "default_timezone",
        deserialize_with = "super::time::deserialize_timezone"
    )]
    pub timezone: super::time::Timezone,
    /// Tenants this deployment admits. The shipped configs start at one; a multi-tenant deployment raises it.
    #[serde(default = "default_max_tenants")]
    pub(crate) max_tenants: i32,
    #[serde(default)]
    pub(crate) limits: Limits,
    #[serde(default)]
    pub(crate) http_timeouts: HttpTimeouts,
    #[serde(default)]
    pub(crate) mcp: Mcp,
    /// Peer networks allowed to reach REST, MCP, and the API documentation.
    #[serde(default)]
    pub(crate) http_allowed_networks: Vec<ipnet::IpNet>,
    /// Reverse proxies whose forwarding header (`server.middlewares.remote_ip.source`) names the caller.
    /// A header from any other peer is ignored, so a client that reaches the server directly cannot choose its own address.
    #[serde(default)]
    pub trusted_proxies: Vec<ipnet::IpNet>,
    /// Networks, beyond the public internet, that a workspace's provider `base_url` may reach.
    #[serde(default)]
    pub provider_allowed_networks: Vec<ipnet::IpNet>,
    /// Serves Swagger UI and the `OpenAPI` document at `/docs`; off unless an operator turns it on.
    #[serde(default)]
    pub(crate) docs_enabled: bool,
    pub embedding: Embedding,
    #[serde(default)]
    pub(crate) rate_limit: RateLimit,
    #[serde(default)]
    pub(crate) db_load_guard: DbLoadGuard,
    #[serde(default)]
    pub(crate) dispatch: Dispatch,
    /// Values for one role, over the ones every role shares.
    #[serde(default)]
    pub(crate) processes: Processes,
    #[serde(default)]
    pub(crate) credentials: Credentials,
}

/// The roles `yorishiro start` runs. The scheduler does not start through it.
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Processes {
    pub(crate) server: Process,
    pub(crate) worker: Process,
    pub(crate) jobs: Process,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Process {
    /// Replaces `queue.num_workers`.
    pub(crate) num_workers: Option<NonZeroU32>,
    /// Replaces `database.max_connections`.
    pub(crate) max_connections: Option<NonZeroU32>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Credentials {
    /// Base64 32-byte key that encrypts credential secrets at rest.
    /// Without it no secret is stored, and `SigV4` verification is unavailable.
    pub(crate) secret_key: Option<String>,
}

impl Settings {
    /// The worker queues this process was started to serve.
    #[must_use]
    pub fn served_queues(&self) -> &[String] {
        &self.served_worker_queues
    }

    /// Whether this process was started to serve the given worker queue.
    #[must_use]
    pub fn serves_worker_queue(&self, queue: &str) -> bool {
        self.served_worker_queues
            .iter()
            .any(|served| served == queue)
    }
}

fn default_worker_targets() -> Vec<String> {
    vec!["worker-target:shared".into()]
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Dispatch {
    pub(crate) publish_concurrency: NonZeroUsize,
    poll_interval_ms: NonZeroU64,
    pub(crate) claim_lease_seconds: u32,
    enqueue_timeout_ms: NonZeroU64,
    /// How long a published delivery may wait without admission before its provider job is checked.
    pub(crate) orphaned_grace_seconds: NonZeroU32,
    /// Bounds provider calls per scheduler run.
    pub(crate) orphaned_batch: NonZeroU64,
}

impl Dispatch {
    pub(crate) const fn poll_interval(self) -> Duration {
        Duration::from_millis(self.poll_interval_ms.get())
    }

    pub(crate) const fn enqueue_timeout(self) -> Duration {
        Duration::from_millis(self.enqueue_timeout_ms.get())
    }
}

impl Default for Dispatch {
    fn default() -> Self {
        Self {
            publish_concurrency: NonZeroUsize::MIN.saturating_add(3),
            poll_interval_ms: NonZeroU64::MIN.saturating_add(499),
            claim_lease_seconds: 30,
            enqueue_timeout_ms: NonZeroU64::MIN.saturating_add(4_999),
            orphaned_grace_seconds: NonZeroU32::MIN.saturating_add(5 * 60 - 1),
            orphaned_batch: NonZeroU64::MIN.saturating_add(49),
        }
    }
}

/// Operator-tunable deployment limits.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Limits {
    /// `Retry-After` advertised while maintenance is on, when the caller does not name one.
    pub(crate) maintenance_retry_after_seconds: u32,
    /// How long the API trail keeps a row before the scheduler deletes it.
    /// Zero is rejected, as it would delete the whole trail.
    pub(crate) audit_retention_days: NonZeroU32,
    /// How long a finished queue job keeps its record before the scheduler deletes it.
    pub(crate) queue_retention_days: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            maintenance_retry_after_seconds: 300,
            audit_retention_days: NonZeroU32::MIN.saturating_add(364),
            queue_retention_days: 30,
        }
    }
}

impl Limits {
    pub(crate) fn audit_cutoff(self) -> loco_rs::Result<chrono::DateTime<chrono::FixedOffset>> {
        crate::data::time::now()
            .checked_sub_days(chrono::Days::new(u64::from(
                self.audit_retention_days.get(),
            )))
            .map(crate::data::time::database_instant)
            .ok_or_else(|| {
                loco_rs::Error::Message(
                    "settings.limits.audit_retention_days is out of range".into(),
                )
            })
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
#[expect(
    clippy::struct_field_names,
    reason = "serialized timeout settings retain explicit units in their keys"
)]
pub(crate) struct HttpTimeouts {
    /// One embedding request to an OpenAI-compatible provider.
    pub(crate) embedding_request_seconds: NonZeroU64,
    /// One batch through the in-process local embedding model.
    pub(crate) local_embedding_seconds: NonZeroU64,
    /// Connecting to the host that serves the local model files.
    pub(crate) model_fetch_connect_seconds: NonZeroU64,
    /// Reading from it.
    pub(crate) model_fetch_read_seconds: NonZeroU64,
    /// One OIDC discovery or token call.
    pub(crate) oauth_discovery_seconds: NonZeroU64,
    /// One sample request when saving workspace provider credentials.
    pub(crate) provider_check_seconds: NonZeroU64,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            embedding_request_seconds: NonZeroU64::MIN.saturating_add(29),
            local_embedding_seconds: NonZeroU64::MIN.saturating_add(29),
            model_fetch_connect_seconds: NonZeroU64::MIN.saturating_add(29),
            model_fetch_read_seconds: NonZeroU64::MIN.saturating_add(59),
            oauth_discovery_seconds: NonZeroU64::MIN.saturating_add(9),
            provider_check_seconds: NonZeroU64::MIN.saturating_add(9),
        }
    }
}

const fn default_timezone() -> super::time::Timezone {
    chrono_tz::UTC
}

const fn default_max_tenants() -> i32 {
    super::tenant_policy::DEFAULT_TENANT_CAP
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Mcp {
    pub(crate) oauth: Option<McpOAuth>,
    /// Host authorities to accept; empty accepts any Host.
    #[serde(default)]
    pub(crate) allowed_hosts: Vec<String>,
    /// Seconds between keep-alive pings on an event stream, so a proxy does not close an idle one. Zero sends none.
    pub(crate) sse_keep_alive_seconds: u64,
    /// Seconds a session may sit idle before the server closes it. Zero keeps sessions until the client ends them.
    pub(crate) session_idle_seconds: u64,
}

impl Default for Mcp {
    fn default() -> Self {
        Self {
            oauth: None,
            allowed_hosts: Vec::new(),
            sse_keep_alive_seconds: 15,
            session_idle_seconds: 300,
        }
    }
}

/// Public clients for MCP authorization. Off when omitted.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpOAuth {
    /// Public origin that serves the OAuth metadata and endpoints.
    pub(crate) origin: String,
    /// Canonical MCP URLs. The first is the default when the client omits its target.
    #[serde(default)]
    pub(crate) resources: Vec<String>,
    /// Callbacks added to the built-in ones: a name and its URL.
    /// A URL matches exactly, except that a loopback host alone, such as `http://localhost`, matches any port and path on it.
    #[serde(default)]
    pub(crate) clients: Vec<McpClientNote>,
    /// Allows only the callbacks in `clients`, for every kind of client; an empty list then allows none.
    #[serde(default)]
    pub(crate) clients_exclusive: bool,
}

/// One allowed client: a name and the callback URL it uses.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpClientNote {
    #[expect(
        dead_code,
        reason = "the name labels the entry for people; matching uses the URL"
    )]
    pub(crate) name: String,
    pub(crate) url: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Embedding {
    pub provider: EmbeddingProvider,
    pub(crate) dimensions: usize,
    pub(crate) base_url: Option<String>,
    pub(crate) api_key: String,
    pub(crate) model: Option<String>,
    pub(crate) send_dimensions_param: bool,
    #[serde(default)]
    pub(crate) query_instruction: String,
    #[serde(default)]
    pub(crate) document_prefix: String,
    pub(crate) local_model: String,
    #[serde(default = "default_local_max_sequence_length")]
    pub(crate) local_max_sequence_length: NonZeroUsize,
    /// Maximum concurrent provider calls in one worker process.
    #[serde(default = "default_provider_concurrency")]
    pub(crate) provider_concurrency: NonZeroUsize,
    /// Maximum wait for a search query's embedding, including queue submission.
    #[serde(default = "default_query_timeout_ms")]
    pub query_timeout_ms: u64,
}

const fn default_query_timeout_ms() -> u64 {
    15_000
}

const fn default_local_max_sequence_length() -> NonZeroUsize {
    NonZeroUsize::MIN.saturating_add(511)
}

const fn default_provider_concurrency() -> NonZeroUsize {
    NonZeroUsize::MIN
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingProvider {
    None,
    Local,
    Openai,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct RateLimit {
    /// Authentication attempts allowed per window.
    pub(crate) auth_max_requests: NonZeroU32,
    /// Length of that window.
    pub(crate) auth_window_seconds: NonZeroU64,
    /// Search embedding tokens allowed per minute.
    pub(crate) search_tokens_per_minute: NonZeroU32,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            auth_max_requests: NonZeroU32::MIN.saturating_add(9),
            auth_window_seconds: NonZeroU64::MIN.saturating_add(59),
            search_tokens_per_minute: NonZeroU32::MIN.saturating_add(99_999),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct DbLoadGuard {
    /// Zero disables the guard.
    pub(crate) threshold: i64,
    pub(crate) sustain_seconds: NonZeroU64,
    pub(crate) poll_seconds: NonZeroU64,
}

impl Default for DbLoadGuard {
    fn default() -> Self {
        Self {
            threshold: 0,
            sustain_seconds: NonZeroU64::MIN.saturating_add(29),
            poll_seconds: NonZeroU64::MIN.saturating_add(4),
        }
    }
}

/// The context's config stays the source of truth: a context whose config was replaced after boot (a second application in one process, a reconfigured test context) reads its own values.
pub(crate) fn configured(ctx: &loco_rs::app::AppContext) -> loco_rs::Result<Settings> {
    ctx.config.settings::<Settings>()
}
