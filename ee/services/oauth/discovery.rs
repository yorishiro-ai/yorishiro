//! OIDC discovery, authorization-code exchange, and JWKS retrieval.
//!
//! URL policy, timeout and response parsing stay in the production client.

use std::time::Duration;

use ipnet::IpNet;
use jsonwebtoken::jwk::JwkSet;
use reqwest::Client;
use serde::Deserialize;

use crate::YorishiroError;
use crate::error::ResultExt;

/// `true` for a host that only ever means "this machine": the one case an `http://` OIDC endpoint is legitimate.
/// Every other host must be reached over `https://`.
fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `true` for a URL this crate is willing to send an OIDC discovery/JWKS/token request to: `https://`, or plain `http://` if the host is loopback (see `is_loopback_host`).
pub(crate) fn is_https_or_loopback(url: &reqwest::Url) -> bool {
    url.scheme() == "https" || url.host_str().is_some_and(is_loopback_host)
}

/// Applies `is_https_or_loopback`, and the rule for any URL a tenant chose: a private address needs the operator's permission.
fn require_allowed_url(url: &str, allowed: &[IpNet]) -> Result<(), YorishiroError> {
    let parsed = reqwest::Url::parse(url).internal()?;
    if !is_https_or_loopback(&parsed) {
        return Err(YorishiroError::Internal(
            format!(
                "refusing a plaintext request to '{url}': OIDC endpoints must use https:// (loopback \
             hosts are exempt for local development)"
            )
            .into(),
        ));
    }
    crate::edition::ee::services::outbound::require_public_host(url, allowed)
}

/// The subset of an OIDC discovery document (`{issuer}/.well-known/openid-configuration`) this crate reads.
#[derive(Debug, Clone, Deserialize)]
pub struct DiscoveryDocument {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
}

#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub id_token: String,
}

/// Every URL it is given comes from a tenant or from the provider that tenant named, so it uses the client for tenant-chosen destinations, which follows no redirect.
pub struct ReqwestOAuthHttp {
    client: Client,
    allowed: Vec<IpNet>,
}

impl ReqwestOAuthHttp {
    #[must_use]
    pub fn new(timeout: Duration, allowed: &[IpNet]) -> Self {
        Self {
            client: crate::edition::ee::services::outbound::tenant_client(timeout, allowed),
            allowed: allowed.to_vec(),
        }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
    ) -> Result<T, YorishiroError> {
        require_allowed_url(url, &self.allowed)?;
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(internal_reqwest)?;
        response_body(response, url).await
    }
}

impl ReqwestOAuthHttp {
    pub async fn fetch_discovery_document(
        &self,
        issuer_url: &str,
    ) -> Result<DiscoveryDocument, YorishiroError> {
        let document: DiscoveryDocument = self
            .get_json(&format!(
                "{}/.well-known/openid-configuration",
                issuer_url.trim_end_matches('/')
            ))
            .await?;
        if document.issuer != issuer_url {
            return Err(YorishiroError::Unauthenticated);
        }
        Ok(document)
    }

    pub async fn exchange_code_for_tokens(
        &self,
        token_endpoint: &str,
        client_id: &str,
        client_secret: &str,
        code: &str,
        redirect_uri: &str,
        pkce_verifier: &str,
    ) -> Result<TokenResponse, YorishiroError> {
        require_allowed_url(token_endpoint, &self.allowed)?;
        let params = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code_verifier", pkce_verifier),
        ];

        let response = self
            .client
            .post(token_endpoint)
            .header(reqwest::header::ACCEPT, "application/json")
            .form(&params)
            .send()
            .await
            .map_err(internal_reqwest)?;

        if !response.status().is_success() {
            let status = response.status();
            tracing::warn!(%status, "OAuth token exchange rejected by provider");
            return Err(YorishiroError::Unauthenticated);
        }

        response_body(response, token_endpoint).await
    }

    pub async fn fetch_jwks(&self, jwks_uri: &str) -> Result<JwkSet, YorishiroError> {
        self.get_json(jwks_uri).await
    }
}

async fn response_body<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    request_url: &str,
) -> Result<T, YorishiroError> {
    if !response.status().is_success() {
        return Err(YorishiroError::Internal(
            format!(
                "request to '{}' failed with status {}",
                request_url,
                response.status()
            )
            .into(),
        ));
    }
    response.json::<T>().await.map_err(internal_reqwest)
}

fn internal_reqwest(error: reqwest::Error) -> YorishiroError {
    YorishiroError::Internal(error.into())
}
