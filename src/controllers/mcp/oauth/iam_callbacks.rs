//! Callbacks this server allows: the built-in providers and the configured list.

use crate::data::settings::McpClientNote;

mod chatgpt;
mod claude;
mod custom;
mod loopback;

trait CallbackProvider {
    fn allows(&self, uri: &str) -> bool;
}

/// Whether an IAM client, which registers no redirect of its own, may use this one.
pub(super) fn allows(uri: &str, clients: &[McpClientNote], exclusive: bool) -> bool {
    let built_in: &[&dyn CallbackProvider] =
        &[&claude::Claude, &chatgpt::ChatGpt, &loopback::Loopback];
    listed(uri, clients) || !exclusive && built_in.iter().any(|provider| provider.allows(uri))
}

/// Whether the configured list names this redirect.
pub(super) fn listed(uri: &str, clients: &[McpClientNote]) -> bool {
    custom::Custom(clients).allows(uri)
}

/// Whether a configured URL can be listed.
pub(super) fn valid_entry(url: &str) -> bool {
    loopback::bare_host(url).is_some() || super::registration::valid_redirect(url)
}
