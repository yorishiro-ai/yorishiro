//! Following an origin template: what has changed upstream, what merging would do, and doing it.
//!
//! Creating a schema from a template belongs to the community schema model.
//! This module flows a template's later edits into the copies.
//!
//! The functions take both a schema connection and `ctx`.
//! The schema is workspace content, read over the RLS-scoped connection.
//! `template_templates` is control-plane data the request role holds no grant on, so it is read through `ctx.db`.
//! Passing `ctx.db` for the schema side would bypass RLS, and passing the scoped connection for the template side would fail with a permission error.

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::schema_schemas::metaschema::{MetaSchemaDefinition, VersioningDiff};
use crate::models::schema_schemas::{self, MergeDiffSummary, SchemaRecord};
use crate::models::template_templates;
use loco_rs::app::AppContext;
use sea_orm::ConnectionTrait;
use uuid::Uuid;

use super::merge::{self, MergePlan};
use crate::edition::ee::dtos::origin::MergeStrategy;

/// What following the origin template would do to this schema.
///
/// Reads the three definitions (the snapshot taken when the copy was made, the template as it stands now, and this schema) and classifies every field that differs.
/// Nothing is written.
///
/// Refuses when a piece is missing: a schema with no origin has nothing to follow.
pub(crate) async fn merge_preview(
    schema_conn: &impl ConnectionTrait,
    ctx: &AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
    target: (Uuid, i32),
) -> Result<MergePlan, YorishiroError> {
    let sides = merge_sides(schema_conn, ctx, tenant_id, workspace_id, target).await?;
    check_relation_merge(&sides.base, &sides.upstream, &sides.local.definition)?;
    Ok(merge::three_way(
        &sides.base,
        &sides.upstream,
        &sides.local.definition,
    ))
}

/// Why merging this template revision into the local definition is refused, if it is.
///
/// A merge does not carry relation types, so a revision that changes them needs the local side to already match.
pub(crate) fn relation_merge_blocker(
    base: &MetaSchemaDefinition,
    upstream: &MetaSchemaDefinition,
    local: &MetaSchemaDefinition,
) -> Option<&'static str> {
    (base.relation_types != upstream.relation_types
        && local.relation_types != upstream.relation_types)
        .then_some(
            "this template revision changes relation types, which are not merged automatically",
        )
}

/// Refuses a template revision that changes relation types, which a merge does not carry.
///
/// Only the caller that merges asks; accepting the upstream definition wholesale does not.
fn check_relation_merge(
    base: &MetaSchemaDefinition,
    upstream: &MetaSchemaDefinition,
    local: &MetaSchemaDefinition,
) -> Result<(), YorishiroError> {
    let Some(message) = relation_merge_blocker(base, upstream, local) else {
        return Ok(());
    };
    Err(YorishiroError::ValidationFailed {
        message: message.into(),
        details: vec![],
        hint: "apply the relation changes to the local schema before merging this revision, or \
               accept the upstream definition"
            .into(),
    })
}

/// The three definitions a merge compares, resolved together so preview and apply refuse on the same grounds.
struct MergeSides {
    base: MetaSchemaDefinition,
    upstream: MetaSchemaDefinition,
    local: SchemaRecord,
    template_id: Uuid,
}

async fn merge_sides(
    schema_conn: &impl ConnectionTrait,
    ctx: &AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
    (schema_id, version): (Uuid, i32),
) -> Result<MergeSides, YorishiroError> {
    let schema =
        schema_schemas::get_exact_version(schema_conn, workspace_id, schema_id, version).await?;

    // `create_schema` installs the merge result as the new active version, so merging an archived version would resurrect an abandoned definition.
    if schema.status != schema_schemas::SchemaStatus::Active {
        return Err(YorishiroError::ValidationFailed {
            message: format!(
                "schema '{schema_id}' is {} and cannot be merged into",
                schema.status
            ),
            details: vec![],
            hint: format!(
                "merge the active version of '{}' instead; GET /api/schemas lists it",
                schema.name
            ),
        });
    }

    let Some(template_id) = schema.origin_template_id else {
        return Err(YorishiroError::ValidationFailed {
            message: format!("schema '{schema_id}' does not follow a template"),
            details: vec![],
            hint: "only a schema created from a template library entry can be merged; create \
                   one with POST /api/schemas and a template_id"
                .to_string(),
        });
    };

    // The publisher takes this lock before changing the template and marking subscribers pending.
    // Holding it until commit prevents acknowledging a revision newer than the one read here.
    crate::db::lock_for_update(schema_conn, &format!("template-origin:{template_id}"))
        .await
        .internal()?;

    let base = schema
        .origin_snapshot
        .clone()
        .or_internal("linked schema has no merge base")?;

    let template = template_templates::get_template(&ctx.db, tenant_id, template_id).await?;

    Ok(MergeSides {
        base,
        upstream: template.definition,
        local: schema,
        template_id,
    })
}

/// Follows the origin template: writes the merged definition as the schema's next version.
///
/// Refuses a merge with conflicts, for the reason [`merge::apply_plan`] gives.
/// With [`MergeStrategy::AcceptUpstream`] it writes the template's definition instead: nothing is merged, so nothing can conflict.
///
/// The result is a new version rather than an edit of the current one, so entities written against the previous definition keep validating against it.
///
/// The new version's merge base is the template as it stands now, not the merged result.
/// The next merge compares from there.
pub(crate) async fn merge_apply(
    schema_conn: &impl ConnectionTrait,
    ctx: &AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
    target: (Uuid, i32),
    strategy: MergeStrategy,
) -> Result<(SchemaRecord, VersioningDiff, MergeDiffSummary), YorishiroError> {
    let sides = merge_sides(schema_conn, ctx, tenant_id, workspace_id, target).await?;

    // The target was read before the version lock; a version created meanwhile would be discarded unseen.
    let active = schema_schemas::get_workspace_schema_locked(schema_conn, workspace_id).await?;
    if active.version != target.1 {
        return Err(YorishiroError::conflict(format!(
            "schema {} is now at version {}; read it again before merging",
            target.0, active.version
        )));
    }

    let (merged, summary) = match strategy {
        MergeStrategy::Merge => {
            check_relation_merge(&sides.base, &sides.upstream, &sides.local.definition)?;
            let plan = merge::three_way(&sides.base, &sides.upstream, &sides.local.definition);
            let merged = merge::apply_plan(&plan, &sides.upstream, &sides.local.definition)?;
            (merged, plan.summary)
        }
        // Nothing is merged, so the summary stays empty; the diff reports what acceptance changes.
        MergeStrategy::AcceptUpstream => (sides.upstream.clone(), MergeDiffSummary::default()),
    };

    let (schema, diff) = schema_schemas::create_schema(
        schema_conn,
        tenant_id,
        workspace_id,
        merged,
        schema_schemas::SchemaOrigin::FromTemplate {
            id: sides.template_id,
            snapshot: sides.upstream,
        },
    )
    .await?;

    Ok((schema, diff, summary))
}

/// Opens the caller's read session and previews merging the schema's origin template.
pub(crate) async fn merge_preview_for_actor(
    ctx: &AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
    version: i32,
) -> Result<MergePlan, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::SchemaBody(schema_id),
        crate::models::iam::policy::Action::PreviewSchemaMerge,
        async |session| {
            // The schema is read on the scoped transaction, the template through `ctx.db`.
            merge_preview(
                session.txn(),
                ctx,
                session.ctx.tenant_id,
                session.workspace_id()?,
                (schema_id, version),
            )
            .await
        },
    )
    .await
}

/// Opens the caller's write session and writes the merged definition as the next version.
pub(crate) async fn merge_apply_for_actor(
    ctx: &AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
    version: i32,
    strategy: MergeStrategy,
) -> Result<crate::edition::ee::dtos::origin::MergeResponse, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::SchemaBody(schema_id),
        Some(crate::models::iam::policy::Action::ApplySchemaMerge),
        async |session| {
            let (schema, diff, summary) = merge_apply(
                session.txn(),
                ctx,
                session.ctx.tenant_id,
                session.workspace_id()?,
                (schema_id, version),
                strategy,
            )
            .await?;
            Ok(crate::edition::ee::dtos::origin::MergeResponse {
                schema,
                diff,
                summary,
            })
        },
    )
    .await
}
