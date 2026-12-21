//! Publishes the official templates as marketplace versions.
//!
//! The templates themselves are written into every deployment's library at start (`models::template_templates::seed_official_library`); this adds a stable marketplace version for each.
//! Bypasses the ownership check of `models::marketplace::publish_version`, since the seed has no authenticated tenant.

use crate::db;
use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::template_versions;
pub use crate::models::template_templates::OFFICIAL_TENANT_ID;
use loco_rs::app::AppContext;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait};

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
    let templates = crate::models::template_templates::official_library(&ctx.db).await?;
    publish(ctx, templates).await
}

/// Publishes each template as a stable marketplace version.
///
/// Idempotent: a new version is published only when the definition differs from the latest one already published.
async fn publish(
    ctx: &AppContext,
    templates: Vec<crate::models::template_templates::OfficialTemplate>,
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
