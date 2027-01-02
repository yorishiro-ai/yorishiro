use axum::extract::State;
use axum::http::header;
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::models::transfer::{MAX_JSONL_MIB, export};

/// Line-delimited JSON export of every schema, entity, and relation belonging to the workspace, one `{"kind":"schema"|"entity"|"relation","record":{...}}` object per line.
pub(crate) async fn export_jsonl(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<impl aide::axum::IntoApiResponse, ApiError> {
    let body = export::export_jsonl_for_actor(&ctx, actor).await?;

    Ok(([(header::CONTENT_TYPE, "application/x-ndjson")], body))
}

pub fn routes() -> Routes {
    Routes::new().tag("community").add(
        "/api/export",
        aide::axum::routing::get_with(export_jsonl, |op| {
            op.id("ExportWorkspace").description("Export the workspace's schemas, entities and relations as JSON Lines. Entity version history is not included. Fails above 10,000 records or 8 MiB. Authorization is per job: a Deny on individual entities or schemas does not apply.")
                .response_with::<200, String, _>(|op| {
                    op.description(&format!(
                        "Newline-delimited JSON export, at most {MAX_JSONL_MIB} MiB and {} records",
                        export::MAX_EXPORT_RECORDS
                    ))
                    .with(|mut op| {
                        let response = op.inner();
                        if let Some(media) =
                            response.content.shift_remove("text/plain; charset=utf-8")
                        {
                            response
                                .content
                                .insert("application/x-ndjson".into(), media);
                        }
                        op
                    })
                })
        }),
    )
}
