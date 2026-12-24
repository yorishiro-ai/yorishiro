use super::{CallbackProvider, McpClientNote};

pub(super) struct Custom<'a>(pub(super) &'a [McpClientNote]);

impl CallbackProvider for Custom<'_> {
    fn allows(&self, uri: &str) -> bool {
        self.0.iter().any(|client| client.url == uri)
    }
}
