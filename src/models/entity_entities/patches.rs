//! Patching several records, each with its own merge patch, and reporting which ones were written.

use sea_orm::TransactionTrait;
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::EntityDataUpdate;
use super::operations::{MAX_BULK_PATCH, write_update};
use crate::error::{ResultExt, YorishiroError};
use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

/// One record and the merge patch for its own data.
#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "EntityPatchItem")]
pub(crate) struct EntityPatch {
    pub entity_id: Uuid,
    /// JSON Merge Patch applied to this record's data.
    pub patch: Map<String, Value>,
}

/// Why one record was not written.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct EntityPatchFailure {
    /// The error code a single update of that record would have returned, or `internal`.
    pub code: String,
    pub message: String,
}

/// What happened to one record of a request.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct EntityPatchOutcome {
    pub entity_id: Uuid,
    pub updated: bool,
    /// Present when `updated` is false.
    pub error: Option<EntityPatchFailure>,
}

fn failure(error: &YorishiroError) -> EntityPatchFailure {
    // The detail of an internal error is logged here and stays out of the reply.
    error.code().map_or_else(
        || EntityPatchFailure {
            code: "internal".into(),
            message: match error {
                YorishiroError::Internal(source) => crate::error::report_internal(source),
                _ => "internal server error",
            }
            .into(),
        },
        |code| EntityPatchFailure {
            code: code.as_str().to_owned(),
            message: error.to_string(),
        },
    )
}

/// The workspace the request writes in.
/// Without a selected workspace, the first record that exists names it, so a missing record is reported on its own instead of failing the request.
async fn resolve_target(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    patches: &[EntityPatch],
) -> Result<WorkspaceTarget, YorishiroError> {
    if let Some(workspace_id) = actor.workspace_id {
        return Ok(WorkspaceTarget::Workspace(workspace_id));
    }
    let mut first_error = None;
    for item in patches {
        match super::workspace_for_actor(&ctx.db, actor, item.entity_id).await {
            Ok(_) => return Ok(WorkspaceTarget::Entity(item.entity_id)),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.unwrap_or_else(|| YorishiroError::not_found("no record was found")))
}

/// Applies each record's own patch, in one request.
///
/// Each record is written in its own savepoint, so a record that fails validation, conflicts or no longer exists is reported and the others are still written.
/// The reply lists every record in the order given.
pub(crate) async fn patch_each_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    patches: Vec<EntityPatch>,
) -> Result<Vec<EntityPatchOutcome>, YorishiroError> {
    if patches.is_empty() {
        return Err(YorishiroError::invalid_input(
            "patches must name at least one record",
            "send [{entity_id, patch}, ...]",
        ));
    }
    if patches.len() > MAX_BULK_PATCH {
        return Err(YorishiroError::invalid_input(
            format!("a request patches at most {MAX_BULK_PATCH} records"),
            "split the request",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    if let Some(duplicate) = patches.iter().find(|item| !seen.insert(item.entity_id)) {
        return Err(YorishiroError::invalid_input(
            format!("entity '{}' appears more than once", duplicate.entity_id),
            "merge its patches into one",
        ));
    }
    let target = resolve_target(ctx, actor, &patches).await?;
    let outcomes = WorkspaceSession::run(
        ctx,
        actor.clone(),
        target,
        Some(Action::UpdateEntity),
        async |session| {
            let txn = session.txn();
            let workspace_id = session.workspace_id()?;
            // Lock in a stable order first, as a bulk patch does, so concurrent requests cannot close a lock cycle.
            let mut order: Vec<Uuid> = patches.iter().map(|item| item.entity_id).collect();
            order.sort();
            for id in &order {
                crate::models::entity_versions::lock_entity(txn, workspace_id, *id).await?;
            }
            let mut outcomes = Vec::with_capacity(patches.len());
            for item in &patches {
                let savepoint = txn.begin().await.internal()?;
                let written = write_update(
                    &savepoint,
                    workspace_id,
                    item.entity_id,
                    EntityDataUpdate::Merge(item.patch.clone()),
                    session.ctx.user_id,
                    None,
                    None,
                )
                .await;
                let written = match written {
                    Ok(record) => crate::workers::embedding_sync::enqueue_many_after_write(
                        ctx,
                        workspace_id,
                        vec![record.id],
                        &savepoint,
                    )
                    .await
                    .map(|()| record),
                    Err(error) => Err(error),
                };
                let outcome = match written {
                    Ok(_) => {
                        savepoint.commit().await.internal()?;
                        None
                    }
                    Err(error) => {
                        // The savepoint's own rollback failing means the transaction is unusable, which fails the request.
                        savepoint.rollback().await.internal()?;
                        Some(failure(&error))
                    }
                };
                outcomes.push(EntityPatchOutcome {
                    entity_id: item.entity_id,
                    updated: outcome.is_none(),
                    error: outcome,
                });
            }
            Ok(outcomes)
        },
    )
    .await?;
    let updated = outcomes.iter().filter(|outcome| outcome.updated).count();
    crate::controllers::middleware::access_log::noted(
        Action::UpdateEntity,
        &serde_json::json!({"updated": updated, "failed": outcomes.len() - updated}),
    );
    // One note per record, so the trail can be searched by the record that changed.
    for outcome in outcomes.iter().filter(|outcome| outcome.updated) {
        crate::controllers::middleware::access_log::noted(
            Action::UpdateEntity,
            &serde_json::json!({"entity_id": outcome.entity_id}),
        );
    }
    Ok(outcomes)
}
