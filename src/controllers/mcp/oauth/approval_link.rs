//! Short-lived browser approvals issued to an authenticated IAM key.

use std::sync::Arc;

use axum::http::{HeaderMap, Uri};

use crate::controllers::middleware::auth::{extract_credential, require_same_origin};
use crate::models::access_keys::AuthContext;

use super::{
    ApiError, AuthorizeQuery, Entity, Json, OAuth, OAuthAudience, PresentedCredential, Query,
    RequestAuth, State, YorishiroError, approval_response, json,
};

#[derive(serde::Deserialize)]
pub(super) struct LinkRequest {
    request_query: String,
}

#[derive(serde::Deserialize)]
pub(super) struct LinkApproval {
    request_query: String,
    ticket: String,
}

#[derive(serde::Deserialize)]
struct Authorization {
    #[serde(flatten)]
    query: AuthorizeQuery,
    code_challenge: String,
}

impl Authorization {
    async fn validate(
        oauth: &OAuth,
        request: &str,
    ) -> Result<(Self, AuthContext, String), YorishiroError> {
        let uri: Uri = format!("/auth/mcp/authorize?{request}")
            .parse()
            .map_err(|_| YorishiroError::Unauthenticated)?;
        if uri.query() != Some(request) {
            return Err(YorishiroError::Unauthenticated);
        }
        let Query(authorization) =
            Query::<Self>::try_from_uri(&uri).map_err(|_| YorishiroError::Unauthenticated)?;
        let query = &authorization.query;
        if !query.client_id.starts_with("YKIA")
            || query.response_type != "code"
            || query.code_challenge_method != "S256"
            || !oauth.allows_resource(OAuthAudience::Mcp, query.resource.as_deref())
        {
            return Err(YorishiroError::Unauthenticated);
        }
        let binding = oauth
            .binding(&query.client_id, &query.redirect_uri, OAuthAudience::Mcp)
            .await?;
        let actor = Entity::oauth_client(&oauth.ctx.db, &query.client_id).await?;
        let binding = oauth.target_binding(binding, OAuthAudience::Mcp, query.resource.as_deref());
        Ok((authorization, actor, binding))
    }
}

pub(super) async fn issue(
    State(oauth): State<Arc<OAuth>>,
    headers: HeaderMap,
    Json(body): Json<LinkRequest>,
) -> Result<(HeaderMap, Json<serde_json::Value>), ApiError> {
    let Some(credential @ PresentedCredential::Basic(_)) = extract_credential(&headers) else {
        return Err(YorishiroError::Unauthenticated.into());
    };
    let caller = RequestAuth::new(&oauth.ctx)
        .authenticate(&credential, &[])
        .await?;
    let (_, owner, _) = Authorization::validate(&oauth, &body.request_query).await?;
    if caller.access_key_id != owner.access_key_id {
        return Err(YorishiroError::Unauthenticated.into());
    }
    let mut link = reqwest::Url::parse(&format!(
        "{}/auth/mcp/authorize?{}",
        oauth.origin, body.request_query
    ))
    .map_err(|_| YorishiroError::Unauthenticated)?;
    // The browser must send back the exact query bound to the ticket.
    if link.query() != Some(body.request_query.as_str()) {
        return Err(YorishiroError::Unauthenticated.into());
    }
    let ticket = Entity::issue_approval_ticket(&oauth.ctx.db, &caller, &body.request_query).await?;
    link.set_fragment(Some(&format!("approval={ticket}")));
    Ok((
        crate::controllers::auth::credential_response_headers(),
        Json(json!({ "url": link.as_str() })),
    ))
}

pub(super) async fn approve(
    State(oauth): State<Arc<OAuth>>,
    headers: HeaderMap,
    Json(body): Json<LinkApproval>,
) -> Result<(HeaderMap, Json<serde_json::Value>), ApiError> {
    require_same_origin(&headers)?;
    let (authorization, owner, binding) =
        Authorization::validate(&oauth, &body.request_query).await?;
    let code = Entity::approve_with_ticket(
        &oauth.ctx.db,
        &owner,
        &body.request_query,
        &body.ticket,
        &authorization.code_challenge,
        &binding,
    )
    .await?;
    approval_response(
        &authorization.query.redirect_uri,
        authorization.query.state.as_deref(),
        &code,
    )
}
