//! Public OAuth client registrations for this authorization server.

use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection, EntityTrait};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
pub(crate) use crate::models::_entities::mcp_oauth_clients::Model;
use crate::models::_entities::mcp_oauth_clients::{ActiveModel, Entity};

crate::models::stamped::stamped_behavior!(id, created);

impl Model {
    pub(crate) async fn register(
        db: &DatabaseConnection,
        redirect_uris: &[String],
    ) -> Result<Uuid, YorishiroError> {
        let row = ActiveModel {
            redirect_uris: Set(serde_json::to_value(redirect_uris).internal()?),
            ..Default::default()
        }
        .insert(db)
        .await
        .internal()?;
        Ok(row.id)
    }

    pub(crate) async fn exists(
        db: &DatabaseConnection,
        client_id: &str,
    ) -> Result<bool, YorishiroError> {
        Ok(Self::find_registered(db, client_id).await?.is_some())
    }

    async fn find_registered(
        db: &DatabaseConnection,
        client_id: &str,
    ) -> Result<Option<Self>, YorishiroError> {
        let Some(id) = Uuid::parse_str(client_id)
            .ok()
            .filter(|id| id.to_string() == client_id)
        else {
            return Ok(None);
        };
        Entity::find_by_id(id).one(db).await.internal()
    }

    /// Deletes registrations older than 30 days; a client still in use registers again.
    pub(crate) async fn purge_stale(db: &DatabaseConnection) -> Result<u64, YorishiroError> {
        use crate::models::_entities::mcp_oauth_clients::Column;
        use sea_orm::{ColumnTrait, QueryFilter};

        let cutoff = (crate::data::time::now() - chrono::Duration::days(30)).fixed_offset();
        let deleted = Entity::delete_many()
            .filter(Column::CreatedAt.lt(cutoff))
            .exec(db)
            .await
            .internal()?;
        Ok(deleted.rows_affected)
    }

    pub(crate) async fn matches(
        db: &DatabaseConnection,
        client_id: &str,
        redirect_uri: &str,
    ) -> Result<bool, YorishiroError> {
        let Some(row) = Self::find_registered(db, client_id).await? else {
            return Ok(false);
        };
        let registered: Vec<String> = serde_json::from_value(row.redirect_uris).internal()?;
        Ok(registered.iter().any(|uri| uri == redirect_uri))
    }
}
