//! A tenant's one OIDC identity provider, and the IAM user a sign-in through it names.
//!
//! Reads and writes go through `ctx.db` (the migration-role connection): a sign-in has no tenant context yet.

use loco_rs::app::AppContext;
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

use super::super::data::provider::validate_url;
use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{tenant_identity_providers::Column, user_users};
use crate::models::access_keys::AuthContext;
use crate::models::iam::policy::Action;
use crate::models::tenant_identity_providers::{ActiveModel, Entity, Model};

pub(crate) async fn configure(
    ctx: &AppContext,
    actor: &AuthContext,
    request: crate::edition::ee::dtos::oauth::SetIdentityProviderRequest,
) -> Result<(), YorishiroError> {
    crate::models::iam::access::run_tenant(
        &ctx.db,
        actor,
        Action::UpdateIdentityProvider,
        async |txn| {
            // The issuer is compared with the provider's own `iss`, which has no trailing slash added.
            let issuer_url = validate_url(ctx, "issuer_url", &request.issuer_url)?.to_owned();
            if !reqwest::Url::parse(&issuer_url)
                .is_ok_and(|url| crate::edition::ee::services::oauth::discovery::is_https_or_loopback(&url))
            {
                return Err(YorishiroError::invalid_input(
                    "issuer_url must use https://",
                    "http:// is accepted only for a loopback host",
                ));
            }
            if request.client_id.is_empty()
                || request.client_secret.is_empty()
                || request.username_claim.is_empty()
            {
                return Err(YorishiroError::invalid_input(
                    "client_id, client_secret and username_claim must not be empty",
                    "copy the client credentials from the identity provider",
                ));
            }
            let client_secret = crate::models::workspace_embedding_keys::seal(
                &request.client_secret,
            )?
            .ok_or_else(|| {
                YorishiroError::invalid_input(
                    "the deployment cannot store a client secret: no credential master key is configured",
                    "set YORISHIRO_CREDENTIAL_SECRET_KEY to a base64 32-byte key",
                )
            })?;
            let active = ActiveModel {
                tenant_id: ActiveValue::Set(actor.tenant_id),
                issuer_url: ActiveValue::Set(issuer_url),
                client_id: ActiveValue::Set(request.client_id),
                client_secret: ActiveValue::Set(client_secret),
                username_claim: ActiveValue::Set(request.username_claim),
                updated_at: ActiveValue::Set(crate::data::time::now().into()),
                ..Default::default()
            };
            super::stamped::upsert(
                txn,
                active,
                [Column::TenantId],
                [
                    Column::IssuerUrl,
                    Column::ClientId,
                    Column::ClientSecret,
                    Column::UsernameClaim,
                    Column::UpdatedAt,
                ],
            )
            .await?;
            crate::models::api_events::record(
                actor,
                Action::UpdateIdentityProvider,
                &serde_json::json!({"tenant_id": actor.tenant_id}),
            )
        },
    )
    .await
}

pub(crate) async fn get_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
) -> Result<Model, YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::GetIdentityProvider, async |txn| {
        find(txn, actor.tenant_id)
            .await?
            .ok_or_else(|| YorishiroError::not_found("no identity provider is configured"))
    })
    .await
}

pub(crate) async fn remove(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
) -> Result<(), YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::DeleteIdentityProvider, async |txn| {
        Entity::delete_by_id(actor.tenant_id)
            .exec(txn)
            .await
            .internal()?;
        crate::models::api_events::record(
            actor,
            Action::DeleteIdentityProvider,
            &serde_json::json!({"tenant_id": actor.tenant_id}),
        )
    })
    .await
}

pub(crate) async fn find(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<Option<Model>, YorishiroError> {
    Entity::find_by_id(tenant_id).one(conn).await.internal()
}

/// The IAM user of `tenant_id` that `name` names, ignoring case as user names do.
/// A root user is bound to no tenant and has no name, so it never matches.
pub(crate) async fn find_user(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    name: &str,
) -> Result<Option<Uuid>, YorishiroError> {
    let user = user_users::Entity::find()
        .filter(user_users::Column::TenantId.eq(tenant_id))
        .filter(user_users::Column::UserNameKey.eq(crate::models::iam::names::name_key(name)))
        .one(conn)
        .await
        .internal()?;
    Ok(user.map(|user| user.id))
}
