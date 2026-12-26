use loco_rs::prelude::*;
use loco_rs::task::Vars;

use crate::edition::ee::models::template_templates as official_templates;

/// `cargo loco task seed_official_templates`
///
/// Publishes the official templates as community-visible marketplace listings.
/// Idempotent: safe to run on every deployment, including every restart.
pub struct SeedOfficialTemplates;

#[async_trait]
impl Task for SeedOfficialTemplates {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "seed_official_templates".to_string(),
            detail: "Publishes the built-in templates to the marketplace: cargo loco task seed_official_templates".to_string(),
        }
    }

    async fn run(&self, app_context: &AppContext, _vars: &Vars) -> Result<()> {
        crate::edition::ee::controllers::middleware::edition::require_active(app_context)
            .map_err(Error::wrap)?;
        let outcome = official_templates::seed_official_templates(app_context)
            .await
            .map_err(Error::wrap)?;

        println!(
            "official templates: {} published, {} updated, {} unchanged",
            outcome.published.len(),
            outcome.updated.len(),
            outcome.unchanged.len()
        );
        for name in outcome.published.iter().chain(outcome.updated.iter()) {
            println!("  {name}");
        }

        Ok(())
    }
}
