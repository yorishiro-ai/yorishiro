//! Patching several records, each with its own merge patch, and reporting which ones were written.

use sea_orm::TransactionTrait;
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::EntityDataUpdate;
use super::operations::{MAX_BULK_PATCH, write_update};
use crate::error::{ResultExt, YorishiroError};
use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

/// One record and the merge patch to apply to its data.
pub(crate) struct EntityPatch {
    pub entity_id: Uuid,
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

fn refuse(message: impl Into<String>, hint: impl Into<String>) -> YorishiroError {
    YorishiroError::ValidationFailed {
        message: message.into(),
        details: vec![],
        hint: hint.into(),
    }
}

fn failure(error: &YorishiroError) -> EntityPatchFailure {
    match error.code() {
        Some(code) => EntityPatchFailure {
            code: code.as_str().to_owned(),
            message: error.to_string(),
        },
        // An internal error is logged where it is made, and its detail stays out of the reply.
        None => EntityPatchFailure {
            code: "internal".into(),
            message: "internal server error".into(),
        },
    }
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
        return Err(refuse(
            "patches must name at least one record",
            "send [{entity_id, patch}, ...]",
        ));
    }
    if patches.len() > MAX_BULK_PATCH {
        return Err(refuse(
            format!("a request patches at most {MAX_BULK_PATCH} records"),
            "split the request",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    if let Some(duplicate) = patches.iter().find(|item| !seen.insert(item.entity_id)) {
        return Err(refuse(
            format!("entity '{}' appears more than once", duplicate.entity_id),
            "merge its patches into one",
        ));
    }
    let target = actor.workspace_id.map_or_else(
        || WorkspaceTarget::Entity(patches[0].entity_id),
        WorkspaceTarget::Workspace,
    );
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
                    Ok(record) => crate::workers::embedding_sync::enqueue_after_write(
                        ctx,
                        workspace_id,
                        record.id,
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
    Ok(outcomes)
}
