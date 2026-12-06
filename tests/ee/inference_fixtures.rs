//! Job arrangements that call the same model operations as the worker.

use sea_orm::ConnectionTrait;
use uuid::Uuid;
use yorishiro::YorishiroError;
use yorishiro::edition::ee::models::inference_jobs;

/// Completes the running attempt through the model operation the worker uses.
pub(crate) async fn complete(
    conn: &impl ConnectionTrait,
    id: Uuid,
    proposed: i64,
    skipped: i64,
) -> Result<(), YorishiroError> {
    let job = inference_jobs::get(conn, id)
        .await?
        .expect("completion fixture requires an existing job");
    assert!(
        inference_jobs::complete_proposals_attempt(conn, id, job.attempt, proposed, skipped)
            .await?
    );
    Ok(())
}

/// Fails the running attempt through the model operation the worker uses.
pub(crate) async fn fail(
    conn: &impl ConnectionTrait,
    id: Uuid,
    message: &str,
) -> Result<(), YorishiroError> {
    let job = inference_jobs::get(conn, id)
        .await?
        .expect("failure fixture requires an existing job");
    assert!(inference_jobs::fail_attempt(conn, id, job.attempt, message).await?);
    Ok(())
}

pub(crate) async fn record_batch(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    job_id: Uuid,
    schema_id: Uuid,
    schema_version: i32,
    fields: impl IntoIterator<Item = (Uuid, String, serde_json::Value)>,
) -> Result<i64, YorishiroError> {
    let job = inference_jobs::get(conn, job_id)
        .await?
        .expect("proposal fixture requires an existing job");
    yorishiro::edition::ee::models::inference_proposals::record_batch_attempt(
        conn,
        workspace_id,
        job_id,
        job.attempt,
        schema_id,
        schema_version,
        fields,
    )
    .await
}
