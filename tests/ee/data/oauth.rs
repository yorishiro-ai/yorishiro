use yorishiro::edition::ee::data::oauth::*;

#[test]
fn default_redirect_uses_the_resolved_listener() {
    let mut server: loco_rs::config::Server = serde_json::from_value(serde_json::json!({
        "binding": "0.0.0.0", "port": 5151, "host": "http://localhost", "ident": null
    }))
    .unwrap();
    assert_eq!(
        default_redirect_uri(&server),
        "http://localhost:5151/auth/oauth/callback"
    );
    server.binding = "::".into();
    assert_eq!(
        default_redirect_uri(&server),
        "http://localhost:5151/auth/oauth/callback"
    );
    server.binding = "127.0.0.1".into();
    assert_eq!(
        default_redirect_uri(&server),
        "http://127.0.0.1:5151/auth/oauth/callback"
    );
    server.port = 8080;
    assert_eq!(
        default_redirect_uri(&server),
        "http://127.0.0.1:8080/auth/oauth/callback"
    );
}

#[test]
fn rewrite_unspecified_host_rewrites_all_interfaces_addresses() {
    assert_eq!(rewrite_unspecified_host("0.0.0.0:8080"), "localhost:8080");
    assert_eq!(rewrite_unspecified_host("[::]:8080"), "localhost:8080");
}

#[test]
fn rewrite_unspecified_host_leaves_a_real_address_alone() {
    assert_eq!(rewrite_unspecified_host("10.0.0.0:8081"), "10.0.0.0:8081");
    assert_eq!(rewrite_unspecified_host("127.0.0.1:8080"), "127.0.0.1:8080");
}

#[test]
fn rewrite_unspecified_host_leaves_a_non_socket_addr_alone() {
    assert_eq!(
        rewrite_unspecified_host("example.com:8080"),
        "example.com:8080"
    );
}
