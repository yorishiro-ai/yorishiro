use loco_rs::prelude::*;

pub(crate) struct EnableTenant;
#[async_trait]
impl Task for EnableTenant {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "enable_tenant".to_string(),
            detail: "Re-enable a disabled tenant; revoked keys stay revoked: tenant_id:<uuid> confirmed_tenant_id:<same-uuid>"
                .to_string(),
        }
    }
    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        let (tenant_id, confirmation) = super::tenant_confirmation(vars)?;
        crate::models::tenant_tenants::retirement::enable_by_operator(
            &ctx.db,
            tenant_id,
            confirmation,
        )
        .await?;
        println!(
            "{}",
            serde_json::json!({"tenant_id": tenant_id, "status": "enabled"})
        );
        Ok(())
    }
}
