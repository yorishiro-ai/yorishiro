use loco_rs::prelude::*;

pub(crate) struct DeleteUser;

#[async_trait]
impl Task for DeleteUser {
    fn task(&self) -> TaskInfo {
        TaskInfo { name: "delete_user".into(), detail: "Delete an account after removing every tenant membership: user_id:<uuid> confirmed_user_id:<same-uuid>".into() }
    }
    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        let user_id = super::uuid_arg(vars, "user_id")?;
        let confirmation = super::uuid_arg(vars, "confirmed_user_id")?;
        let outcome =
            crate::models::user_users::delete_by_operator(&ctx.db, user_id, confirmation).await?;
        let report = match outcome {
            crate::models::user_users::DeletionOutcome::Deleted => {
                serde_json::json!({"user_id": user_id, "status": "deleted"})
            }
            crate::models::user_users::DeletionOutcome::TenantDeletionScheduled {
                tenant_id,
                delete_scheduled_at,
            } => serde_json::json!({
                "user_id": user_id,
                "status": "tenant_deletion_scheduled",
                "tenant_id": tenant_id,
                "delete_scheduled_at": delete_scheduled_at,
            }),
            crate::models::user_users::DeletionOutcome::TenantDeleted { tenant_id } => {
                serde_json::json!({"user_id": user_id, "status": "tenant_deleted", "tenant_id": tenant_id})
            }
        };
        println!("{report}");
        Ok(())
    }
}
