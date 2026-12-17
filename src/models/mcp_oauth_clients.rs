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

    pub(crate) async fn matches(
        db: &DatabaseConnection,
        client_id: &str,
        redirect_uri: &str,
    ) -> Result<bool, YorishiroError> {
        let Some(id) = Uuid::parse_str(client_id)
            .ok()
            .filter(|id| id.to_string() == client_id)
        else {
            return Ok(false);
        };
        let Some(row) = Entity::find_by_id(id).one(db).await.internal()? else {
            return Ok(false);
        };
        let registered: Vec<String> = serde_json::from_value(row.redirect_uris).internal()?;
        Ok(registered.iter().any(|uri| uri == redirect_uri))
    }
}
