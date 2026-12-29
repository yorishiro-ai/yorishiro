//! Fetches an entity's full body together with its relations and connected neighbors, up to `depth` hops away, in one call.

use std::collections::{HashMap, HashSet};

use sea_orm::ConnectionTrait;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::entity_entities::{self, EntityRecord};
use crate::models::entity_relations;
use crate::models::schema_schemas::metaschema::embedding_fields;
use crate::models::schema_schemas::{self, SchemaRecord};

pub(crate) const DEFAULT_RECALL_LIMIT: i64 = 20;

/// Default number of hops `recall_context` traverses when `depth` is omitted.
pub(crate) const DEFAULT_RECALL_DEPTH: i64 = 1;

/// Upper bound on `depth`, clamped in `recall_context`, to prevent runaway fan-out queries on dense graphs.
pub(crate) const MAX_RECALL_DEPTH: i64 = 3;

#[derive(Clone, Serialize, schemars::JsonSchema)]
pub struct RecallRelation {
    pub relation_type: String,
    pub direction: String,
    /// Shallow (only `x-embed` fields in `data`) by default; pass `full: true` to `recall_context` to get every field instead.
    pub neighbor: EntityRecord,
    /// How many hops away from the requested entity this neighbor is (1 = direct neighbor, 2 = neighbor-of-neighbor, etc).
    pub hop_distance: i32,
    /// The relation's target moved on after it was referenced. On an outgoing relation the entity derived from it is unconfirmed until rechecked and refreshed.
    pub stale: bool,
}

#[derive(Clone, Serialize, schemars::JsonSchema)]
pub struct RecallContext {
    /// The requested entity, always with its full `data`.
    pub entity: EntityRecord,
    /// Flat list of every neighbor found within `depth` hops, each tagged with its `hop_distance`.
    /// A neighbor reachable via more than one path is only reported once, at the shortest `hop_distance` it was found at.
    pub relations: Vec<RecallRelation>,
    /// `true` when an expanded node has more relations than the per-node limit.
    pub(crate) truncated: bool,
}

#[derive(Clone, Copy)]
pub struct RecallQuery {
    /// Per-node relation limit, with a minimum of one.
    pub limit: i64,
    pub full: bool,
    /// Clamped to `[1, MAX_RECALL_DEPTH]`.
    pub depth: i64,
}

impl Default for RecallQuery {
    fn default() -> Self {
        Self {
            limit: DEFAULT_RECALL_LIMIT,
            full: false,
            depth: DEFAULT_RECALL_DEPTH,
        }
    }
}

/// Reduces `entity.data` down to only the fields marked `x-embed` in its `entity_type` definition.
/// The body is empty when the entity's schema version does not define that `entity_type`, so one neighbor cannot fail the whole recall.
fn shallow_copy(schema: &SchemaRecord, mut entity: EntityRecord) -> EntityRecord {
    let fields = schema
        .definition
        .entity_types
        .get(&entity.entity_type)
        .map_or_else(Default::default, |def| {
            embedding_fields(&def.fields, &entity.data)
        });

    entity.keep_lapsed_quotes();
    entity.data = Value::Object(fields);
    entity
}

/// `query.depth` controls how many hops are traversed outward from `entity_id`, breadth-first.
///
/// An entity reachable by more than one path is only reported once, tagged with the shortest `hop_distance`, and never re-expanded once visited (so cycles terminate).
pub async fn recall_context(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    query: RecallQuery,
) -> Result<RecallContext, YorishiroError> {
    let limit = query.limit.max(1);
    let depth = query.depth.clamp(1, MAX_RECALL_DEPTH);
    let neighbor_limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let full = query.full;

    let entity = entity_entities::get(conn, workspace_id, entity_id).await?;

    let mut schema_cache: HashMap<(Uuid, i32), SchemaRecord> = HashMap::new();

    let mut visited: HashSet<Uuid> = HashSet::from([entity_id]);
    let mut frontier: Vec<Uuid> = vec![entity_id];
    let mut relations_out = Vec::new();
    let mut relation_ids = Vec::new();
    let mut truncated = false;

    for hop in 1..=depth {
        let mut next_frontier = Vec::new();

        let mut by_pivot = entity_relations::neighbors_batch(
            conn,
            workspace_id,
            &frontier,
            limit.saturating_add(1),
        )
        .await?;

        for &source_id in &frontier {
            let Some(mut node_neighbors) = by_pivot.remove(&source_id) else {
                continue;
            };
            if node_neighbors.len() > neighbor_limit {
                truncated = true;
            }
            node_neighbors.truncate(neighbor_limit);

            for neighbor in node_neighbors {
                if !visited.insert(neighbor.entity.id) {
                    continue;
                }
                next_frontier.push(neighbor.entity.id);

                let neighbor_entity = if full {
                    neighbor.entity
                } else {
                    let record = &neighbor.entity;
                    let key = (record.schema_id, record.schema_version);
                    let schema = if let Some(schema) = schema_cache.get(&key) {
                        schema
                    } else {
                        let schema = schema_schemas::get_exact_version(
                            conn,
                            workspace_id,
                            record.schema_id,
                            record.schema_version,
                        )
                        .await?;
                        schema_cache.entry(key).or_insert(schema)
                    };
                    shallow_copy(schema, neighbor.entity)
                };
                relation_ids.push(neighbor.relation_id);
                relations_out.push(RecallRelation {
                    relation_type: neighbor.relation_type,
                    direction: neighbor.direction,
                    neighbor: neighbor_entity,
                    hop_distance: i32::try_from(hop).internal()?,
                    stale: false,
                });
            }
        }

        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }

    let stale = entity_relations::stale_ids(conn, workspace_id, relation_ids.clone()).await?;
    for (relation, id) in relations_out.iter_mut().zip(&relation_ids) {
        relation.stale = stale.contains(id);
    }

    Ok(RecallContext {
        entity,
        relations: relations_out,
        truncated,
    })
}

/// Opens the caller's read session and recalls an entity with its neighbourhood.
pub(crate) async fn recall_context_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    entity_id: Uuid,
    query: RecallQuery,
) -> Result<RecallContext, YorishiroError> {
    let target = crate::models::iam::access::WorkspaceTarget::Entity(entity_id);
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        target,
        crate::models::iam::policy::Action::RecallEntityContext,
        async |session| {
            recall_context(session.txn(), session.workspace_id()?, entity_id, query).await
        },
    )
    .await
}
