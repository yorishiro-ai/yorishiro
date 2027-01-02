use loco_rs::prelude::*;

pub(crate) struct DeleteUser;

#[async_trait]
impl Task for DeleteUser {
    fn task(&self) -> TaskInfo {
        TaskInfo { name: "delete_user".into(), detail: "Delete an account after removing every tenant membership; a tenant root cannot be deleted: user_id:<uuid> confirmed_user_id:<same-uuid>".into() }
    }
    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        let user_id = super::uuid_arg(vars, "user_id")?;
        let confirmation = super::uuid_arg(vars, "confirmed_user_id")?;
        crate::models::user_users::delete_by_operator(&ctx.db, user_id, confirmation).await?;
        println!(
            "{}",
            serde_json::json!({"user_id": user_id, "status": "deleted"})
        );
        Ok(())
    }
}
