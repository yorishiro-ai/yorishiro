use loco_rs::prelude::*;

pub struct PurgeOauthClients;

#[async_trait]
impl Task for PurgeOauthClients {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "purge_oauth_clients".into(),
            detail: "Remove OAuth client registrations older than 30 days".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, _vars: &task::Vars) -> Result<()> {
        crate::models::mcp_oauth_clients::Model::purge_stale(&ctx.db).await?;
        Ok(())
    }
}
