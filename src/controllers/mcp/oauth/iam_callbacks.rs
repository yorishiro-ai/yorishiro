//! Callback providers for IAM clients without a dynamic registration.

use crate::data::settings::McpClientNote;

mod chatgpt;
mod claude;
mod custom;

trait CallbackProvider {
    fn allows(&self, uri: &str) -> bool;
}

pub(super) fn allows(uri: &str, clients: &[McpClientNote]) -> bool {
    let custom = custom::Custom(clients);
    let providers: &[&dyn CallbackProvider] = &[&claude::Claude, &chatgpt::ChatGpt, &custom];
    providers.iter().any(|provider| provider.allows(uri))
}
