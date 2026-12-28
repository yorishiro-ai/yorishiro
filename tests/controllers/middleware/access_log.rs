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

#[test]
fn a_declared_write_on_read_path_is_a_write_even_though_it_arrives_as_a_get() {
    let writes = ["/auth/example/callback".to_owned()];
    assert!(!request_is_read_only(
        "GET",
        "/auth/example/callback",
        &writes
    ));
    assert!(request_is_read_only("GET", "/auth/example/status", &writes));
    assert!(request_is_read_only("GET", "/api/entities", &writes));
    assert!(!request_is_read_only("POST", "/api/entities", &writes));
    assert!(request_is_read_only(
        "POST",
        "/api/simulate-principal-policy",
        &writes
    ));
    assert!(request_is_read_only("POST", "/mcp", &writes));
    for path in [
        "/api/workspaces/w/inbox/observe",
        "/api/entities/e/thinning",
    ] {
        assert!(request_is_read_only("POST", path, &writes), "{path}");
    }
    assert!(!request_is_read_only(
        "POST",
        "/api/entities/e/x/thinning",
        &writes
    ));
}
