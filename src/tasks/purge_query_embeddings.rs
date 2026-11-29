use loco_rs::prelude::*;

pub(crate) struct PurgeQueryEmbeddings;

#[async_trait]
impl Task for PurgeQueryEmbeddings {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "purge_query_embeddings".into(),
            detail: "Remove expired search query requests and legacy dispatches".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, _vars: &task::Vars) -> Result<()> {
        crate::models::query_embedding_requests::Entity::purge_expired(&ctx.db).await?;
        crate::models::queue_job_dispatch_outbox::purge_legacy_queries(&ctx.db).await?;
        Ok(())
    }
}
