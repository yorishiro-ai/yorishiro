use super::CallbackProvider;

pub(super) struct ChatGpt;

impl CallbackProvider for ChatGpt {
    fn allows(&self, uri: &str) -> bool {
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
}
