//! Publishes the official templates as marketplace versions and shares community templates between tenants.
//!
//! The templates themselves are written into every deployment's library at start (`models::template_templates::seed_official_library`); this adds a stable marketplace version for each.
//! Bypasses the ownership check of `models::marketplace::publish_version`, since the seed has no authenticated tenant.

use crate::db;
use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::template_versions;
pub use crate::models::template_templates::OFFICIAL_TENANT_ID;
use crate::models::template_templates::{
    Column, Entity, OfficialTemplate, TemplateSharing, TemplateVisibility,
};
use loco_rs::app::{AppContext, SharedStore};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
};
use std::sync::{Arc, Weak};
use uuid::Uuid;

/// What one seeding run did.
/// Callers report it; nothing branches on it.
#[derive(Default)]
pub struct SeedOutcome {
    pub published: Vec<String>,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
}

/// Publishes every official template as a stable marketplace version, writing the library first.
///
/// Idempotent: a new version is published only when the definition differs from the latest one already published.
pub async fn seed_official_templates(ctx: &AppContext) -> Result<SeedOutcome, YorishiroError> {
    super::marketplace::require_postgres(&ctx.db, "publishing a template version")?;
    let templates = crate::models::template_templates::seed_official_library(&ctx.db).await?;
    publish(ctx, templates).await
}

/// Publishes the library as the start hook left it.
///
/// The hook writes the library before initializers run; a task does not run it, so it calls [`seed_official_templates`] instead.
pub async fn publish_official_templates(ctx: &AppContext) -> Result<SeedOutcome, YorishiroError> {
    super::marketplace::require_postgres(&ctx.db, "publishing a template version")?;
    let templates = official_library(&ctx.db).await?;
    publish(ctx, templates).await
}

/// Publishes each template as a stable marketplace version.
async fn publish(
    ctx: &AppContext,
    templates: Vec<OfficialTemplate>,
) -> Result<SeedOutcome, YorishiroError> {
    let mut outcome = SeedOutcome::default();

    for template in templates {
        let (template_id, name, definition_json) =
            (template.id, template.title, template.definition);

        // The advisory lock is transaction-scoped, so the comparison and the publish share one transaction:
        // processes that start together do not both publish the same definition.
        let txn = ctx.db.begin().await.internal()?;
        db::lock_for_update(&txn, &format!("template-version:{template_id}"))
            .await
            .internal()?;
        // The newest version of any status is the comparison point, so an unchanged definition publishes nothing.
        let latest = template_versions::Entity::find()
            .filter(template_versions::Column::TemplateId.eq(template_id))
            .order_by_desc(template_versions::Column::Version)
            .limit(1)
            .one(&txn)
            .await
            .internal()?;

        match latest {
            Some(latest) => {
                crate::edition::ee::models::marketplace::TemplateVersionStatus::from_stored(
                    &latest.status,
                )?;
                if latest.definition == definition_json {
                    outcome.unchanged.push(name.clone());
                    continue;
                }
                outcome.updated.push(name.clone());
            }
            None => {
                outcome.published.push(name.clone());
            }
        }

        // A draft is visible only to its owning tenant, which has no members, so the seed publishes stable.
        let request = crate::edition::ee::models::marketplace::PublishVersionRequest {
            definition: Some(definition_json),
            source_schema_name: None,
            changelog: Some(format!("Official template '{name}'")),
            status: crate::edition::ee::models::marketplace::TemplateVersionStatus::Stable,
        };
        crate::edition::ee::models::marketplace::insert_next_version(
            &txn,
            template_id,
            &request,
            None,
            None,
        )
        .await?;
        txn.commit().await.internal()?;
    }

    Ok(outcome)
}

/// The current built-in official templates already in the library.
async fn official_library(
    conn: &impl ConnectionTrait,
) -> Result<Vec<OfficialTemplate>, YorishiroError> {
    let ids: Vec<Uuid> = crate::data::templates::templates()
        .map(|template| template.id)
        .collect();
    let rows = Entity::find()
        .filter(Column::TenantId.eq(OFFICIAL_TENANT_ID))
        .filter(Column::Id.is_in(ids))
        .order_by_asc(Column::Id)
        .all(conn)
        .await
        .internal()?;
    Ok(rows
        .into_iter()
        .map(|row| OfficialTemplate {
            id: row.id,
            title: row.title,
            definition: row.definition,
        })
        .collect())
}

/// While a licence is active, tenants see each other's community templates.
struct LicensedSharing(
    /// The policy is stored in the shared store, so a strong reference would keep the store alive.
    Weak<SharedStore>,
);

impl TemplateSharing for LicensedSharing {
    /// Another tenant's template is visible only once it is community-visible and has a version other than a draft.
    /// The row holds the live definition, which with only drafts is unpublished work in progress.
    fn shared(&self) -> Option<Condition> {
        use sea_orm::sea_query::Query;

        if !crate::edition::ee::controllers::middleware::edition::active_in_weak(&self.0) {
            return None;
        }
        let published = Query::select()
            .column(template_versions::Column::TemplateId)
            .from(template_versions::Entity)
            .and_where(template_versions::Column::Status.ne("draft"))
            .to_owned();
        Some(
            Condition::all()
                .add(Column::Visibility.eq(TemplateVisibility::Community.as_db_str()))
                .add(Column::Id.in_subquery(published)),
        )
    }
}

pub(crate) fn install_sharing(ctx: &AppContext) {
    let sharing: Arc<dyn TemplateSharing> =
        Arc::new(LicensedSharing(Arc::downgrade(&ctx.shared_store)));
    ctx.shared_store.insert(sharing);
}
