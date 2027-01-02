use loco_rs::prelude::*;
use loco_rs::task::Vars;

pub struct PurgeAuditEvents;

#[async_trait]
impl Task for PurgeAuditEvents {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "purge_audit_events".into(),
            detail: "Delete API trail rows older than the configured retention, and import bodies abandoned for more than 7 days".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, _vars: &Vars) -> Result<()> {
        let cutoff = crate::data::settings::configured(ctx)?
            .limits
            .audit_cutoff()?;
        let deleted = crate::models::api_events::purge_before(&ctx.db, cutoff).await?;
        // Keep an old body while its import can still run.
        let abandoned = crate::models::import_staging::purge_before(
            &ctx.db,
            (crate::data::time::now() - chrono::Duration::days(7)).fixed_offset(),
        )
        .await?;
        println!(
            "{}",
            serde_json::json!({"deleted": deleted, "abandoned_imports": abandoned})
        );
        Ok(())
    }
}
