mod discovery;

use serde_json::json;
use yorishiro::YorishiroError;
use yorishiro::edition::ee::services::oauth::discovery::ReqwestOAuthHttp;
use yorishiro::edition::ee::services::oauth::{
    OAuthConfig, build_authorize_redirect, handle_callback,
};

/// The client production uses, with the loopback stubs allowed as an operator would.
fn http() -> ReqwestOAuthHttp {
    ReqwestOAuthHttp::new(
        std::time::Duration::from_secs(10),
        &["127.0.0.0/8".parse().unwrap()],
    )
}

fn config(issuer_url: String) -> OAuthConfig {
    OAuthConfig {
        issuer_url,
        client_id: "client-id".into(),
        client_secret: "client-secret".into(),
        redirect_uri: "http://localhost:5150/auth/oauth/callback".into(),
        state_signing_key: b"signing key".to_vec(),
        username_claim: "email".into(),
    }
}

async fn json_server(
    body: serde_json::Value,
) -> (
    String,
    crate::http_stub::HttpStub,
    tokio::sync::oneshot::Receiver<Vec<u8>>,
) {
    if body.get("authorization_endpoint").is_some() {
        let issuer = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let observed = issuer.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let stub = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/.well-known/openid-configuration",
            axum::routing::get(move |request: axum::extract::Request| {
                let mut body = body.clone();
                body["issuer"] = serde_json::json!(observed.lock().unwrap().clone());
                let response = body.clone();
                let sender = tx.lock().unwrap().take();
                if let Some(tx) = sender {
                    let _ = tx.send(
                        format!(
                            "{} {} {:?}",
                            request.method(),
                            request.uri(),
                            request.version()
                        )
                        .into_bytes(),
                    );
                }
                async move { axum::Json(response) }
            }),
        ))
        .await;
        *issuer.lock().unwrap() = stub.url.clone();
        return (stub.url.clone(), stub, rx);
    }
    let body = body.to_string();
    discovery::start_server(&format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    ))
    .await
}

#[tokio::test]
async fn authorize_uses_production_discovery() {
    let (issuer, _server_stub, server) = json_server(json!({
        "authorization_endpoint": "https://idp.example/authorize",
        "token_endpoint": "https://idp.example/token",
        "jwks_uri": "https://idp.example/jwks",
    }))
    .await;
    let redirect = build_authorize_redirect(&config(issuer), uuid::Uuid::nil(), &http())
        .await
        .unwrap();
    assert!(redirect.url.starts_with("https://idp.example/authorize?"));
    assert!(redirect.url.contains("code_challenge_method=S256"));
    let url = reqwest::Url::parse(&redirect.url).unwrap();
    let pairs = url
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(pairs["nonce"], pairs["code_challenge"]);
    assert_ne!(redirect.csrf_cookie_value, "");
    let request = server.await.unwrap();
    assert!(
        String::from_utf8_lossy(&request).starts_with("GET /.well-known/openid-configuration ")
    );
}

#[tokio::test]
async fn callback_uses_production_discovery_exchange_and_jwks_before_verifying_token() {
    let (token_endpoint, _token_server_stub, token_server) =
        json_server(json!({"id_token": "not-a-jwt"})).await;
    let (jwks_uri, _jwks_server_stub, jwks_server) = json_server(json!({"keys": []})).await;
    let (issuer, _discovery_server_stub, discovery_server) = json_server(json!({
        "authorization_endpoint": "https://idp.example/authorize",
        "token_endpoint": token_endpoint,
        "jwks_uri": jwks_uri,
    }))
    .await;
    let result = handle_callback(&config(issuer), "authorization-code", "verifier", &http()).await;
    assert!(matches!(result, Err(YorishiroError::Unauthenticated)));
    discovery_server.await.unwrap();
    jwks_server.await.unwrap();
    let request = token_server.await.unwrap();
    let request = String::from_utf8_lossy(&request);
    assert!(request.starts_with("POST / "));
    assert!(request.contains("code=authorization-code"));
    assert!(request.contains("grant_type=authorization_code"));
    assert!(request.contains("code_verifier="));
}

/// An identity provider whose ID token carries `sso@example.com`, verified, with `changes` applied: a `null` removes a claim, anything else replaces it.
pub(crate) async fn identity_provider(changes: serde_json::Value) -> crate::http_stub::HttpStub {
    use aws_lc_rs::digest::{SHA256, digest};
    use base64::Engine;
    use jsonwebtoken::{Algorithm, EncodingKey, Header};

    let generated = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA"])
        .output()
        .unwrap();
    assert!(generated.status.success());
    let key = EncodingKey::from_rsa_pem(&generated.stdout).unwrap();
    let mut jwk = jsonwebtoken::jwk::Jwk::from_encoding_key(&key, Algorithm::RS256).unwrap();
    jwk.common.key_id = Some("test".into());

    let issuer = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let (discovery_issuer, token_issuer) = (issuer.clone(), issuer.clone());
    let router = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum::routing::get(move || {
                let issuer = discovery_issuer.lock().unwrap().clone();
                async move {
                    axum::Json(json!({
                        "issuer": issuer,
                        "authorization_endpoint": format!("{issuer}/authorize"),
                        "token_endpoint": format!("{issuer}/token"),
                        "jwks_uri": format!("{issuer}/jwks"),
                    }))
                }
            }),
        )
        .route(
            "/token",
            axum::routing::post(move |form: String| {
                // The PKCE challenge of the flow's verifier is also its nonce.
                let verifier = form
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("code_verifier="))
                    .unwrap();
                let nonce = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(digest(&SHA256, verifier.as_bytes()).as_ref());
                let mut claims = json!({
                    "iss": token_issuer.lock().unwrap().clone(),
                    "aud": "client-id",
                    "sub": "subject",
                    "exp": chrono::Utc::now().timestamp() + 60,
                    "nonce": nonce,
                    "email": "sso@example.com",
                    "email_verified": true,
                });
                let claims_map = claims.as_object_mut().unwrap();
                for (claim, value) in changes.as_object().unwrap() {
                    if value.is_null() {
                        claims_map.remove(claim);
                    } else {
                        claims_map.insert(claim.clone(), value.clone());
                    }
                }
                let mut header = Header::new(Algorithm::RS256);
                header.kid = Some("test".into());
                let token = jsonwebtoken::encode(&header, &claims, &key).unwrap();
                async move { axum::Json(json!({ "id_token": token })) }
            }),
        )
        .route(
            "/jwks",
            axum::routing::get(move || {
                let keys = json!({ "keys": [jwk] });
                async move { axum::Json(keys) }
            }),
        );
    let stub = crate::http_stub::HttpStub::start(router).await;
    *issuer.lock().unwrap() = stub.url.clone();
    stub
}

#[tokio::test]
async fn an_id_token_needs_both_issuer_and_audience() {
    for (changes, accepted) in [
        (json!({}), true),
        (json!({"iss": null}), false),
        (json!({"aud": null}), false),
        (json!({"nonce": "another"}), false),
    ] {
        let provider = identity_provider(changes.clone()).await;
        let result =
            handle_callback(&config(provider.url.clone()), "code", "verifier", &http()).await;
        assert_eq!(result.is_ok(), accepted, "changed {changes}");
    }
}
