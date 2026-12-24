use super::CallbackProvider;

pub(super) struct Claude;

impl CallbackProvider for Claude {
    fn allows(&self, uri: &str) -> bool {
        uri == "https://claude.ai/api/mcp/auth_callback"
    }
}
