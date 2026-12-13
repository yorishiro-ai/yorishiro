mod trail;

use yorishiro::controllers::middleware::access_log::{path_only, request_is_read_only};

#[test]
fn access_log_target_excludes_oauth_query_parameters() {
    let uri = "/auth/oauth/callback?code=do-not-log-code&state=do-not-log-state";

    let parsed = uri.parse().expect("test URI must parse");
    let path = path_only(&parsed);

    assert_eq!(path, "/auth/oauth/callback");
    assert!(!path.contains("do-not-log-code"));
    assert!(!path.contains("do-not-log-state"));
}

/// The identity provider redirects the browser with `GET`, but the callback provisions the user and issues a login key, so maintenance must refuse it and the audit trail must record it as a write.
#[test]
fn the_oauth_callback_is_a_write_even_though_it_arrives_as_a_get() {
    assert!(!request_is_read_only("GET", "/auth/oauth/callback"));
    assert!(request_is_read_only("GET", "/auth/oauth/status"));
    assert!(request_is_read_only("GET", "/api/entities"));
    assert!(!request_is_read_only("POST", "/api/entities"));
    assert!(request_is_read_only(
        "POST",
        "/api/simulate-principal-policy"
    ));
    assert!(request_is_read_only("POST", "/mcp"));
}
