use sea_orm::{DatabaseConnection, DatabaseTransaction};

use crate::error::YorishiroError;
use crate::models::access_keys::AuthContext;

pub(crate) async fn workspace_transaction(
    db: &DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
) -> Result<DatabaseTransaction, YorishiroError> {
    crate::models::iam::access::begin_authorized(
        db,
        actor,
        action,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id: actor.require_workspace()?,
        },
    )
    .await
}
