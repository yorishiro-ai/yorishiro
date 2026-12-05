use chrono::{DateTime, FixedOffset};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::super::models::compute_nodes::NodeSession;

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RegisterNode {
    pub model: String,
    pub capacity: i32,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct Session {
    pub node_id: Uuid,
    pub generation: i32,
}

impl From<Session> for NodeSession {
    fn from(session: Session) -> Self {
        Self {
            id: session.node_id,
            generation: session.generation,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct NodeState {
    pub node_id: Uuid,
    pub generation: i32,
    pub status: String,
    pub lease_until: Option<DateTime<FixedOffset>>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct NodePath {
    pub node_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct NodeAvailability {
    #[serde(flatten)]
    pub state: NodeState,
    pub model: String,
    pub capacity: i32,
    pub occupied: u64,
    pub available: u64,
}

impl From<crate::models::compute_nodes::Model> for NodeState {
    fn from(node: crate::models::compute_nodes::Model) -> Self {
        Self {
            node_id: node.id,
            generation: node.generation,
            status: node.status,
            lease_until: node.lease_until,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ChunkWork {
    pub chunk_id: Uuid,
    pub attempt: i32,
    pub model: String,
    pub dimensions: usize,
    pub document_prefix: String,
    pub inputs: Vec<ChunkInput>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ChunkPath {
    pub chunk_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ChunkInput {
    pub entity_id: Uuid,
    pub sync_token: String,
    pub text: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SubmitChunk {
    pub session: Session,
    pub chunk_id: Uuid,
    pub attempt: i32,
    pub model: String,
    pub vectors: Vec<ChunkVector>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct FailChunk {
    pub session: Session,
    pub chunk_id: Uuid,
    pub attempt: i32,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ChunkVector {
    pub entity_id: Uuid,
    pub sync_token: String,
    pub vector: Vec<f32>,
}
