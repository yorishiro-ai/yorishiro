use super::{CallbackProvider, McpClientNote, loopback};

pub(super) struct Custom<'a>(pub(super) &'a [McpClientNote]);

impl CallbackProvider for Custom<'_> {
    fn allows(&self, uri: &str) -> bool {
        self.0.iter().any(|client| {
            client.url == uri
                || loopback::bare_host(&client.url)
                    .is_some_and(|host| loopback::host(uri) == Some(host))
        })
    }
}
