//! Publishes the official template library as marketplace versions when a process starts, after the migrations.

use loco_rs::app::{AppContext, Initializer};
use loco_rs::prelude::async_trait;

use loco_rs::Result;

/// The marketplace is PostgreSQL-only; a failure is logged and does not stop the process, since the listings are not needed to serve requests.
pub(crate) struct PublishOfficialTemplates;

#[async_trait]
impl Initializer for PublishOfficialTemplates {
    fn name(&self) -> String {
        "publish-official-templates".to_string()
    }

    async fn before_run(&self, ctx: &AppContext) -> Result<()> {
        if !crate::edition::ee::controllers::middleware::edition::is_active(ctx)
            || !crate::db::is_postgres(&ctx.db)
        {
            return Ok(());
        }
        match crate::edition::ee::models::template_templates::publish_official_templates(ctx).await
        {
            Ok(outcome) => tracing::info!(
                target: "yorishiro::marketplace",
                published = outcome.published.len(),
                updated = outcome.updated.len(),
                unchanged = outcome.unchanged.len(),
                "official templates are published"
            ),
            Err(error) => tracing::error!(
                target: "yorishiro::marketplace",
                %error,
                "publishing the official templates failed; the marketplace has no official listings until `cargo loco task seed_official_templates` succeeds"
            ),
        }
        Ok(())
    }
}
