//! Callbacks this server allows: the built-in providers and the configured list.

use crate::data::settings::McpClientNote;

/// Whether an IAM client, which registers no redirect of its own, may use this one.
pub(super) fn allows(uri: &str, clients: &[McpClientNote], exclusive: bool) -> bool {
    listed(uri, clients)
        || !exclusive && (claude(uri) || chatgpt(uri) || loopback_host(uri).is_some())
}

/// Whether the configured list names this redirect.
pub(super) fn listed(uri: &str, clients: &[McpClientNote]) -> bool {
    clients.iter().any(|client| {
        client.url == uri
            || bare_loopback_host(&client.url).is_some_and(|host| loopback_host(uri) == Some(host))
    })
}

/// Whether a configured URL can be listed.
pub(super) fn valid_entry(url: &str) -> bool {
    bare_loopback_host(url).is_some() || super::registration::valid_redirect(url)
}

fn claude(uri: &str) -> bool {
    uri == "https://claude.ai/api/mcp/auth_callback"
}

fn chatgpt(uri: &str) -> bool {
    uri == "https://chatgpt.com/connector_platform_oauth_redirect"
        || uri
            .strip_prefix("https://chatgpt.com/connector/oauth/")
            .is_some_and(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
}

/// The host of a plain HTTP loopback URL: a local client listens on a port it picks itself.
fn loopback_host(uri: &str) -> Option<&'static str> {
    let url = reqwest::Url::parse(uri).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    ["127.0.0.1", "[::1]", "localhost"]
        .into_iter()
        .find(|host| url.host_str() == Some(host))
}

/// The host when the URL names nothing else, such as `http://localhost`.
fn bare_loopback_host(url: &str) -> Option<&'static str> {
    let authority = url.strip_suffix('/').unwrap_or(url);
    loopback_host(url).filter(|host| authority.strip_prefix("http://") == Some(*host))
}
