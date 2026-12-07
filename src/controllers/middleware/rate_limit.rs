//! A per-key fixed-window rate limiter, applied to the credential routes reachable without a bearer token.
//!
//! `crate::app::RouteMounts` collects those paths as route groups are mounted, so the limiter never learns which edition added them.
//!
//! Keyed by client IP; a request without `ConnectInfo` shares one bucket.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ONE_MINUTE: Duration = Duration::from_secs(60);
const GC_BUCKET_THRESHOLD: usize = 128;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

pub struct RateLimiter {
    max_requests: u32,
    window: Duration,
    guarded_paths: Vec<&'static str>,
    buckets: Mutex<Buckets>,
}

struct Buckets {
    entries: HashMap<String, (Instant, u32)>,
    swept_at: Instant,
}

/// The key one client address is counted under.
/// An IPv6 network hands a single subscriber a whole /64, so counting each address separately would give an attacker billions of buckets.
fn address_key(address: std::net::IpAddr) -> String {
    match address.to_canonical() {
        std::net::IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{}/64", std::net::Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        v4 @ std::net::IpAddr::V4(_) => v4.to_string(),
    }
}

impl RateLimiter {
    #[must_use]
    pub fn new(max_requests: u32, window: Duration) -> Self {
        Self {
            max_requests,
            window,
            guarded_paths: Vec::new(),
            buckets: Mutex::new(Buckets {
                entries: HashMap::new(),
                swept_at: Instant::now(),
            }),
        }
    }

    /// Any other path passes through untouched.
    #[must_use]
    pub(crate) fn guarding(mut self, paths: &[&'static str]) -> Self {
        self.guarded_paths = paths.to_vec();
        self
    }

    pub(crate) fn auth(config: &crate::data::settings::Settings) -> Self {
        Self::new(
            config.rate_limit.auth_max_requests,
            Duration::from_secs(config.rate_limit.auth_window_seconds),
        )
    }

    /// Keyed by workspace rather than by IP: a search is authenticated, so the workspace is known and is the thing whose consumption matters.
    /// The default is high enough that ordinary use never reaches it: it is there to bound a runaway agent, not to ration.
    pub(crate) fn search(config: &crate::data::settings::Settings) -> Self {
        Self::new(config.rate_limit.search_tokens_per_minute, ONE_MINUTE)
    }

    /// Charges `cost` to every key, or charges none and returns the seconds until the blocked keys have room again.
    ///
    /// A quota counted in requests treats a one-word query and a paragraph alike, though the second costs the embedding model proportionally more.
    /// Charging the token count instead bounds the work rather than the call count.
    ///
    /// A single request larger than the whole window is still admitted, once: rejecting it would make that query permanently impossible rather than merely expensive, and the bucket is left exhausted so the next one waits.
    /// The window resets lazily on the first call after it elapses, rather than on a background timer.
    fn admit(&self, keys: &[String], cost: u32) -> Result<(), u32> {
        let mut state = self.buckets.lock().expect("rate limiter mutex poisoned");
        let now = Instant::now();

        // Lazy GC, at most once a window: a bucket older than the window is dead, and sweeping more often only repeats the same scan while an attacker keeps the map large.
        // Without it, rotating source addresses would grow the map without limit (the rate limiter itself becoming a DoS vector).
        if state.entries.len() > GC_BUCKET_THRESHOLD
            && now.duration_since(state.swept_at) >= self.window
        {
            let window = self.window;
            state
                .entries
                .retain(|_, (start, _)| now.duration_since(*start) < window);
            state.swept_at = now;
        }
        let buckets = &mut state.entries;

        let wait = keys
            .iter()
            .filter_map(|key| {
                let (start, used) = buckets.get(key)?;
                let remaining = self.window.checked_sub(now.duration_since(*start))?;
                (*used > 0 && used.saturating_add(cost) > self.max_requests).then_some(remaining)
            })
            .max();
        if let Some(wait) = wait {
            let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            return Err(u32::try_from(seconds).unwrap_or(u32::MAX).max(1));
        }
        for key in keys {
            let entry = buckets.entry(key.clone()).or_insert((now, 0));
            if now.duration_since(entry.0) >= self.window {
                *entry = (now, 0);
            }
            entry.1 = entry.1.saturating_add(cost);
        }
        drop(state);
        Ok(())
    }
}

/// Charged before embedding, since embedding is the work the budget protects.
/// The server holds no tokenizer, so a query costs one token per four bytes, rounded up.
pub fn charge_search_tokens(
    limiter: &RateLimiter,
    workspaces: &[uuid::Uuid],
    query_text: &str,
) -> Result<(), crate::error::YorishiroError> {
    let tokens = u32::try_from(query_text.len().div_ceil(4)).unwrap_or(u32::MAX);
    let keys: Vec<_> = workspaces.iter().map(ToString::to_string).collect();
    limiter.admit(&keys, tokens).map_err(|retry_after| {
        tracing::warn!(tokens, "search token budget exhausted");
        crate::error::YorishiroError::RateLimited {
            message: "a requested workspace has spent its search token budget for the minute"
                .to_string(),
            retry_after,
        }
    })
}

pub async fn enforce(
    State(limiter): State<Arc<RateLimiter>>,
    req: Request,
    next: Next,
) -> Response {
    if !limiter.guarded_paths.contains(&req.uri().path()) {
        return next.run(req).await;
    }

    let key = super::client_network::client_ip(req.extensions())
        .map_or_else(|| "unknown".to_string(), address_key);

    if let Err(retry_after) = limiter.admit(std::slice::from_ref(&key), 1) {
        // Logged so an operator can see abuse (credential brute-forcing) that the access log would otherwise show only as anonymous 429s.
        tracing::warn!(client = %key, path = %req.uri().path(), "auth rate limit exceeded");
        return crate::controllers::ApiError(crate::error::YorishiroError::RateLimited {
            message: "too many requests".to_string(),
            retry_after,
        })
        .into_response();
    }

    next.run(req).await
}
