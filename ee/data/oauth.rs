//! The deployment's part of `OAuth2`/OIDC sign-in: where identity providers redirect back to.
//! Each tenant configures its own provider, see `ee::models::tenant_identity_providers`.

use loco_rs::config::{Config, Server};
use serde::Deserialize;

use crate::YorishiroError;

/// `initializers.oauth.redirect_uri`, defaulting to the resolved listener for local testing.
pub(crate) fn redirect_uri(config: &Config) -> Result<String, YorishiroError> {
    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Settings {
        redirect_uri: Option<String>,
    }
    let settings: Settings = config
        .initializers
        .as_ref()
        .and_then(|values| values.get("oauth"))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| YorishiroError::Internal("invalid initializers.oauth configuration".into()))?
        .unwrap_or_default();
    Ok(settings
        .redirect_uri
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_redirect_uri(&config.server)))
}

/// `http://{host}/auth/oauth/callback`, using the server's actual binding and port using the resolved listener.
///
/// This default only covers local testing; a real deployment sets `YORISHIRO_OAUTH_REDIRECT_URI` explicitly.
#[must_use]
pub fn default_redirect_uri(server: &Server) -> String {
    let binding = &server.binding;
    let binding = if binding.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{binding}]")
    } else {
        binding.clone()
    };
    let bind = format!("{binding}:{}", server.port);
    format!(
        "http://{}/auth/oauth/callback",
        rewrite_unspecified_host(&bind)
    )
}

/// Rewrites `host:port` to `localhost:port` when the host is an all-interfaces bind address (`0.0.0.0` or `::`), leaving everything else as given.
///
/// Parses the whole string as a [`std::net::SocketAddr`] rather than doing a substring replace, which would corrupt an address like `10.0.0.0:8081` into `1localhost:8081`.
/// A `bind` that is not a valid `SocketAddr` at all passes through unchanged.
#[must_use]
pub fn rewrite_unspecified_host(bind: &str) -> String {
    match bind.parse::<std::net::SocketAddr>() {
        Ok(addr) if addr.ip().is_unspecified() => format!("localhost:{}", addr.port()),
        _ => bind.to_string(),
    }
}
