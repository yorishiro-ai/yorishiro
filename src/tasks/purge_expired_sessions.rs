use loco_rs::prelude::*;

pub(crate) struct PurgeExpiredSessions;

#[async_trait]
impl Task for PurgeExpiredSessions {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "purge_expired_sessions".into(),
            detail: "Remove expired temporary credentials and unusable key secrets, and encrypt stored provider keys".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, _vars: &task::Vars) -> Result<()> {
        crate::models::access_keys::Entity::purge_expired_sessions(&ctx.db).await?;
        crate::models::workspace_embedding_keys::seal_stored(&ctx.db).await?;
        Ok(())
    }
}
