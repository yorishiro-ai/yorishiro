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

    /// Deletes registrations not used for 31 days; a client that is still used keeps its grant.
    ///
    /// The extra day covers the once-a-day use record: a refresh token issued just before it can live 30 more days.
    pub(crate) async fn purge_stale(db: &DatabaseConnection) -> Result<u64, YorishiroError> {
        use crate::models::_entities::mcp_oauth_clients::Column;
        use sea_orm::{ColumnTrait, QueryFilter};

        let cutoff = crate::data::time::now()
            .checked_sub_days(chrono::Days::new(31))
            .map(|cutoff| cutoff.fixed_offset())
            .ok_or_else(|| {
                YorishiroError::Internal("oauth client retention is out of range".into())
            })?;
        // A registration that has never been used is judged by its creation time.
        let mut deleted = Entity::delete_many()
            .filter(Column::LastUsedAt.is_null())
            .filter(Column::CreatedAt.lt(cutoff))
            .exec(db)
            .await
            .internal()?
            .rows_affected;
        deleted += Entity::delete_many()
            .filter(Column::LastUsedAt.lt(cutoff))
            .exec(db)
            .await
            .internal()?
            .rows_affected;
        Ok(deleted)
    }

    pub(crate) async fn check_redirect(
        db: &DatabaseConnection,
        client_id: &str,
        redirect_uri: &str,
    ) -> Result<RedirectCheck, YorishiroError> {
        let Some(row) = Self::find_registered(db, client_id).await? else {
            return Ok(RedirectCheck::UnknownClient);
        };
        let registered: Vec<String> = serde_json::from_value(row.redirect_uris).internal()?;
        if !registered.iter().any(|uri| uri == redirect_uri) {
            return Ok(RedirectCheck::Mismatch);
        }
        Self::touch(db, row.id, row.last_used_at).await?;
        Ok(RedirectCheck::Matched)
    }

    /// Records a use at most once a day, so a busy client does not write on every request.
    async fn touch(
        db: &DatabaseConnection,
        id: Uuid,
        last_used_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    ) -> Result<(), YorishiroError> {
        use crate::models::_entities::mcp_oauth_clients::Column;
        use sea_orm::{ColumnTrait, QueryFilter};

        let now = crate::data::time::now().fixed_offset();
        if last_used_at.is_some_and(|last| now - last < chrono::Duration::hours(24)) {
            return Ok(());
        }
        Entity::update_many()
            .col_expr(
                Column::LastUsedAt,
                sea_orm::sea_query::Expr::value(Some(now)),
            )
            .filter(Column::Id.eq(id))
            .exec(db)
            .await
            .internal()?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedirectCheck {
    UnknownClient,
    Mismatch,
    Matched,
}
