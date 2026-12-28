//! The `scene_arrivals` table: how often a scene was reached, so declared reference outcomes have a denominator.
//!
//! An arrival is counted when the caller reaches the scene, never derived from the outcomes declared later.
//! It fixes the versions of the material at hand. A shadow arrival keeps its outcomes to itself, so a trial of a stopped rule never counts as use.

use std::collections::BTreeMap;

use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect,
    sea_query::{Expr, ExprTrait},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::dtos::entity_references::ReferenceDeclaration;
use crate::error::{ResultExt, YorishiroError};
use crate::models::access_keys::AuthContext;
use crate::models::entity_reference_counts::{MAX_REFERENCES, require_records};
use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

pub use crate::models::_entities::scene_arrivals::{ActiveModel, Column, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created);

/// One record at hand when the scene was reached, at the version the caller saw.
#[derive(Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Material {
    pub entity_id: Uuid,
    pub version: i32,
}

/// The arrival that was counted.
#[derive(Serialize, schemars::JsonSchema)]
pub struct Arrival {
    pub arrival_id: Uuid,
}

/// The counts of one scene. Shadow arrivals are apart from every other count.
#[derive(Default, Serialize, schemars::JsonSchema)]
pub struct SceneStats {
    pub with_material: SceneCounts,
    pub without_material: SceneCounts,
    pub shadow: SceneCounts,
    /// Arrivals without material since the last one with it: a long run points at the trigger rather than at a wide entrance.
    pub consecutive_without_material: u64,
}

#[derive(Default, Serialize, schemars::JsonSchema)]
pub struct SceneCounts {
    pub arrivals: u64,
    /// Arrivals whose outcomes were declared afterwards.
    pub declared: u64,
    /// The share of arrivals with no declaration; absent, meaning unmeasured, when there are no arrivals.
    pub undeclared_rate: Option<f64>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct SceneSummary {
    /// Keyed by scene. A scene that is absent has no counted arrival: unmeasured, not zero use.
    pub scenes: BTreeMap<String, SceneStats>,
}

pub(crate) fn require_scene(scene: &str) -> Result<(), YorishiroError> {
    if scene.split_whitespace().eq([scene]) {
        return Ok(());
    }
    Err(YorishiroError::invalid_input(
        format!("scene '{scene}' is not one word"),
        "use a single word such as 'chat' or 'search'",
    ))
}

pub(crate) async fn record_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    scene: String,
    materials: Vec<Material>,
    shadow: bool,
) -> Result<Arrival, YorishiroError> {
    require_scene(&scene)?;
    if materials.len() > MAX_REFERENCES {
        return Err(YorishiroError::invalid_input(
            format!("name at most {MAX_REFERENCES} materials"),
            "split the material into several scenes",
        ));
    }
    let workspace_id =
        crate::models::iam::access::select_workspace(&ctx.db, actor, Action::RecordEntityReference)
            .await?;
    WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Workspace(workspace_id),
        Some(Action::RecordEntityReference),
        async |session| {
            let ids = materials
                .iter()
                .map(|material| material.entity_id)
                .collect();
            require_records(session.txn(), workspace_id, &ids).await?;
            let arrival_id = crate::db::ordered_id();
            ActiveModel {
                id: ActiveValue::Set(arrival_id),
                workspace_id: ActiveValue::Set(workspace_id),
                scene: ActiveValue::Set(scene),
                actor_id: ActiveValue::Set(session.ctx.access_key_id),
                has_material: ActiveValue::Set(!materials.is_empty()),
                materials: ActiveValue::Set(serde_json::to_value(&materials).internal()?),
                shadow: ActiveValue::Set(shadow),
                outcomes: ActiveValue::Set(None),
                declared_at: ActiveValue::Set(None),
                ..Default::default()
            }
            .insert(session.txn())
            .await
            .internal()?;
            Ok(Arrival { arrival_id })
        },
    )
    .await
}

pub(crate) async fn summary_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    scene: Option<String>,
) -> Result<SceneSummary, YorishiroError> {
    let workspace_id = crate::models::iam::access::read_workspace(
        &ctx.db,
        actor,
        Action::GetEntityReferenceSummary,
    )
    .await?;
    WorkspaceSession::snapshot_read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Workspace(workspace_id),
        Action::GetEntityReferenceSummary,
        async |session| summarize(session.txn(), workspace_id, scene.as_deref()).await,
    )
    .await
}

async fn summarize(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    scene: Option<&str>,
) -> Result<SceneSummary, YorishiroError> {
    let in_workspace = || {
        let select = Entity::find().filter(Column::WorkspaceId.eq(workspace_id));
        match scene {
            Some(scene) => select.filter(Column::Scene.eq(scene)),
            None => select,
        }
    };
    let groups = in_workspace()
        .select_only()
        .column(Column::Scene)
        .column(Column::HasMaterial)
        .column(Column::Shadow)
        .column_as(Expr::col(Column::Id).count(), "arrivals")
        .column_as(Expr::col(Column::DeclaredAt).count(), "declared")
        .group_by(Column::Scene)
        .group_by(Column::HasMaterial)
        .group_by(Column::Shadow)
        .into_tuple::<(String, bool, bool, i64, i64)>()
        .all(conn)
        .await
        .internal()?;

    let mut scenes: BTreeMap<String, SceneStats> = BTreeMap::new();
    for (scene, has_material, shadow, arrivals, declared) in groups {
        let stats = scenes.entry(scene).or_default();
        let counts = if shadow {
            &mut stats.shadow
        } else if has_material {
            &mut stats.with_material
        } else {
            &mut stats.without_material
        };
        // Shadow arrivals with and without material are two groups of one count.
        counts.arrivals += arrivals.unsigned_abs();
        counts.declared += declared.unsigned_abs();
        #[expect(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
        let rate = (counts.arrivals > 0)
            .then(|| (counts.arrivals - counts.declared) as f64 / counts.arrivals as f64);
        counts.undeclared_rate = rate;
    }

    // shortcut: two queries per scene; group them when a workspace names hundreds of scenes.
    for (scene, stats) in &mut scenes {
        let live = || {
            Entity::find()
                .filter(Column::WorkspaceId.eq(workspace_id))
                .filter(Column::Scene.eq(scene.as_str()))
                .filter(Column::Shadow.eq(false))
        };
        let last = live()
            .filter(Column::HasMaterial.eq(true))
            .order_by_desc(Column::Id)
            .one(conn)
            .await
            .internal()?;
        let mut after = live();
        if let Some(last) = last {
            after = after.filter(Column::Id.gt(last.id));
        }
        stats.consecutive_without_material = after.count(conn).await.internal()?;
    }
    Ok(SceneSummary { scenes })
}

/// Closes an arrival with the outcomes declared for it, once.
/// Returns whether it is a shadow arrival, whose outcomes stay on it and add nothing to the records' counts.
pub(crate) async fn declare(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    arrival_id: Uuid,
    references: &[ReferenceDeclaration],
) -> Result<bool, YorishiroError> {
    let arrival = Entity::find_by_id(arrival_id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found("scene arrival was not found"))?;
    if references
        .iter()
        .any(|reference| reference.scene != arrival.scene)
    {
        return Err(YorishiroError::invalid_input(
            format!("this arrival was recorded for scene '{}'", arrival.scene),
            "declare its outcomes under that scene",
        ));
    }
    if arrival.shadow {
        let materials: Vec<Material> = serde_json::from_value(arrival.materials).internal()?;
        if references.iter().any(|reference| {
            !materials
                .iter()
                .any(|material| material.entity_id == reference.entity_id)
        }) {
            return Err(YorishiroError::invalid_input(
                "a shadow arrival judges only the material fixed when it was recorded",
                "declare outcomes for those records",
            ));
        }
    }
    let closed = Entity::update_many()
        .col_expr(
            Column::Outcomes,
            Expr::value(serde_json::to_value(references).internal()?),
        )
        .col_expr(
            Column::DeclaredAt,
            Expr::value(sea_orm::prelude::DateTimeWithTimeZone::from(
                crate::data::time::now(),
            )),
        )
        .filter(Column::Id.eq(arrival_id))
        .filter(Column::DeclaredAt.is_null())
        .exec(conn)
        .await
        .internal()?;
    if closed.rows_affected == 0 {
        return Err(YorishiroError::invalid_input(
            "this scene arrival was already declared",
            "record a new arrival for another pass through the scene",
        ));
    }
    Ok(arrival.shadow)
}
