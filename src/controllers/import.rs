use crate::controllers::Accepted;
use axum::extract::{DefaultBodyLimit, Path};
use axum::{Json, extract::State};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::openapi::Routes;
use crate::dtos::jobs::{ImportJobAccepted, ImportJobStatus};

/// Line-delimited JSON import in the same format `GET /api/export` produces: one `{"kind":"schema"|"entity"|"relation","record":{...}}` object per line.
/// The worker applies every record in one transaction.
/// Poll `/api/import-jobs/{import_job_id}` for completion.
pub(crate) async fn import_jsonl(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    body: String,
) -> Result<Accepted<ImportJobAccepted>, ApiError> {
    let import_job_id = crate::workers::import::enqueue_for_actor(&ctx, actor, body).await?;
    Ok(Accepted(ImportJobAccepted { import_job_id }))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .add(
            "/api/import-jobs",
            aide::axum::routing::post_with(import_jsonl, |op| op.id("CreateImportJob").description("Bulk-import schemas/entities/relations from a JSON Lines document in the \
                           export format. Poll the returned job ID with get_import_job. \
                           The worker applies every record in one transaction or rolls everything back. \
                           If the encoded MCP request exceeds the HTTP body limit, send raw JSONL to POST /api/import-jobs instead.")).layer(
                DefaultBodyLimit::max(crate::models::transfer::MAX_JSONL_BYTES),
            ),
        )
        .add(
            "/api/import-jobs/{import_job_id}",
            aide::axum::routing::get_with(import_job_status, |op| {
                document_tool(
                    op.id("GetImportJob"),
                    "get_import_job",
                    "Poll a queued JSON Lines import by ID",
                )
            }),
        )
}

async fn import_job_status(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::ImportJobIdPath { import_job_id }): Path<
        crate::dtos::common::ImportJobIdPath,
    >,
) -> Result<Json<ImportJobStatus>, ApiError> {
    Ok(Json(ImportJobStatus {
        import_job_id,
        status: crate::models::queue_job_lifecycles::import_job_status_for_actor(
            &ctx,
            actor,
            import_job_id,
        )
        .await?,
    }))
}
