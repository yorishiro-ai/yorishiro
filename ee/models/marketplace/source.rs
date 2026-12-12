//! Resolves a named schema to the active definition and the identity to record at publication.

use sea_orm::{ColumnTrait, DatabaseTransaction, EntityTrait, QueryFilter};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::_entities::schema_bodies;
use crate::models::access_keys::AuthContext;
use crate::models::iam::{
    access,
    names::name_key,
    policy::{Action, Resource},
};
use crate::models::schema_schemas;

/// The body UUID stays internal; the tenant and name form the published source.
pub(crate) struct ResolvedSchemaSource {
    pub(super) schema_id: Uuid,
    pub(super) tenant_id: Uuid,
    pub(super) name: String,
    pub(super) definition: Value,
}

pub(super) async fn resolve(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    name: &str,
) -> Result<ResolvedSchemaSource, YorishiroError> {
    let tenant_id = actor.tenant_id;
    let body = schema_bodies::Entity::find()
        .filter(schema_bodies::Column::TenantId.eq(tenant_id))
        .filter(schema_bodies::Column::NameKey.eq(name_key(name)))
        .one(txn)
        .await
        .internal()?
        .or_not_found("the source schema was not found")?;
    let workspace_id = access::check_workspace_target(txn, actor, body.workspace_id).await?;

    access::require_iam_action(
        txn,
        actor,
        Action::GetActiveSchema,
        Resource::Workspace {
            tenant_id,
            workspace_id,
        },
    )
    .await?;

    // Read from the resolved body even if its name is concurrently reused in the tenant.
    let active = schema_schemas::get_workspace_schema(txn, workspace_id).await?;
    if active.schema_body_id != Some(body.id) {
        return Err(YorishiroError::not_found("the source schema was not found"));
    }

    Ok(ResolvedSchemaSource {
        schema_id: body.id,
        tenant_id,
        name: body.name,
        definition: serde_json::to_value(active.definition).internal()?,
    })
}
