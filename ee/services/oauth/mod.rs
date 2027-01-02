//! OAuth2/OIDC login primitives.
//!
//! Each tenant's provider lives in `models::tenant_identity_providers`; browser state lives beside `controllers::oauth`.

pub mod discovery;
mod id_token;

use aws_lc_rs::digest::{SHA256, digest};
use base64::Engine;
use uuid::Uuid;

use crate::YorishiroError;
use crate::edition::ee::controllers::oauth::state_token;

/// One tenant's identity provider, with what this deployment adds to talk to it.
pub struct OAuthConfig {
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: String,
    /// Where the provider redirects back to after the user authenticates.
    pub redirect_uri: String,
    /// HMAC key used to sign the `state` parameter that round-trips through the provider.
    pub state_signing_key: Vec<u8>,
    /// The ID token claim whose value is the IAM user name.
    pub username_claim: String,
}

/// Everything `GET /auth/oauth/authorize` needs to build its redirect and set the CSRF cookie that binds the flow to this browser (see `state_token` module docs).
pub struct AuthorizeRedirect {
    pub url: String,
    pub csrf_cookie_value: String,
}

/// Builds the provider's authorize URL (the OAuth 2.0 authorize endpoint) with a freshly issued, signed `state` (see `state_token`) and PKCE challenge (RFC 7636) attached.
///
/// `openid email profile` is a fixed scope request, not configurable.
pub async fn build_authorize_redirect(
    config: &OAuthConfig,
    tenant_id: Uuid,
    http: &discovery::ReqwestOAuthHttp,
) -> Result<AuthorizeRedirect, YorishiroError> {
    let discovery = http.fetch_discovery_document(&config.issuer_url).await?;
    let issued = state_token::issue(&config.state_signing_key, tenant_id);

    let url = url_with_query(
        &discovery.authorization_endpoint,
        &[
            ("response_type", "code"),
            ("client_id", &config.client_id),
            ("redirect_uri", &config.redirect_uri),
            ("scope", "openid email profile"),
            ("state", &issued.state),
            ("code_challenge", &issued.pkce_challenge),
            ("code_challenge_method", "S256"),
            ("nonce", &issued.pkce_challenge),
        ],
    )?;

    Ok(AuthorizeRedirect {
        url,
        csrf_cookie_value: issued.csrf_cookie_value,
    })
}

/// Verifies `state` and the CSRF cookie it is bound to (see `state_token` module docs), before any of its content is trusted.
///
/// `csrf_cookie_value` is `None` when the browser presented no CSRF cookie at all: treated the same as a mismatched cookie.
pub fn verify_state(
    signing_key: &[u8],
    state: &str,
    csrf_cookie_value: Option<&str>,
) -> Result<state_token::VerifiedState, YorishiroError> {
    let verified = state_token::verify(signing_key, state).ok_or_else(|| {
        tracing::warn!("OAuth callback rejected: invalid or expired state parameter");
        YorishiroError::Unauthenticated
    })?;

    let cookie_hash_matches = csrf_cookie_value
        .map(state_token::hash_csrf_cookie)
        .is_some_and(|hash| hash == verified.csrf_hash);
    if !cookie_hash_matches {
        tracing::warn!(
            "OAuth callback rejected: CSRF cookie missing or did not match the state parameter"
        );
        return Err(YorishiroError::Unauthenticated);
    }
    Ok(verified)
}

/// Exchanges `code` for tokens, verifies the returned ID token and returns the user name its configured claim carries.
///
/// An `email` claim names nobody unless the provider says it is verified.
pub async fn handle_callback(
    config: &OAuthConfig,
    code: &str,
    pkce_verifier: &str,
    http: &discovery::ReqwestOAuthHttp,
) -> Result<String, YorishiroError> {
    let discovery = http.fetch_discovery_document(&config.issuer_url).await?;

    let tokens = http
        .exchange_code_for_tokens(
            &discovery.token_endpoint,
            &config.client_id,
            &config.client_secret,
            code,
            &config.redirect_uri,
            pkce_verifier,
        )
        .await?;

    let jwks = http.fetch_jwks(&discovery.jwks_uri).await?;
    let claims = id_token::verify(
        &tokens.id_token,
        &jwks,
        &config.issuer_url,
        &config.client_id,
    )?;
    let expected_nonce = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(digest(&SHA256, pkce_verifier.as_bytes()).as_ref());
    if claims.nonce.as_deref() != Some(expected_nonce.as_str()) {
        return Err(YorishiroError::Unauthenticated);
    }

    let verified = config.username_claim != "email"
        || claims.other.get("email_verified") == Some(&serde_json::Value::Bool(true));
    claims
        .other
        .get(&config.username_claim)
        .and_then(serde_json::Value::as_str)
        .filter(|_| verified)
        .map(str::to_owned)
        .ok_or_else(|| {
            tracing::warn!("OAuth ID token carries no usable user name claim");
            YorishiroError::Unauthenticated
        })
}

/// Builds `base` (the provider's `authorization_endpoint`) with `params` appended as a query string.
/// Returns an error rather than panicking on a malformed `base`, since it comes from an external, unvalidated network response.
fn url_with_query(base: &str, params: &[(&str, &str)]) -> Result<String, YorishiroError> {
    let mut url = reqwest::Url::parse(base).map_err(|err| {
        YorishiroError::Internal(
            format!("provider's authorization_endpoint '{base}' is not a valid URL: {err}").into(),
        )
    })?;
    url.query_pairs_mut().extend_pairs(params.iter().copied());
    Ok(url.to_string())
}
