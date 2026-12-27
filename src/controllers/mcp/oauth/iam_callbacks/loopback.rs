use super::CallbackProvider;

/// A local client, which listens on a port it picks itself.
pub(super) struct Loopback;

impl CallbackProvider for Loopback {
    fn allows(&self, uri: &str) -> bool {
        host(uri).is_some()
    }
}

/// The host of a plain HTTP loopback URL.
pub(super) fn host(uri: &str) -> Option<&'static str> {
    let url = reqwest::Url::parse(uri).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    ["127.0.0.1", "[::1]", "localhost"]
        .into_iter()
        .find(|host| url.host_str() == Some(host))
}

/// The host when the URL names nothing else, such as `http://localhost`.
pub(super) fn bare_host(url: &str) -> Option<&'static str> {
    let authority = url.strip_suffix('/').unwrap_or(url);
    host(url).filter(|host| authority.strip_prefix("http://") == Some(*host))
}
