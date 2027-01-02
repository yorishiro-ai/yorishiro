//! Entity model: records, the embedding-sync token reads, and the operations in its submodules (CRUD, migration, snapshots, validation).

use crate::error::{ResultExt, YorishiroError};
use chrono::{DateTime, Utc};
use sea_orm::ExprTrait;
use sea_orm::QuerySelect;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

mod migration;
mod operations;
mod patches;
mod snapshots;
pub(crate) mod thinning;
pub(crate) use snapshots::{forget_entity, require_job_snapshots};
mod validation;

use crate::models::_entities::entity_entities::Column;
pub use crate::models::_entities::entity_entities::{ActiveModel, Entity, Model};
use crate::models::db_enum::db_enum;
use crate::models::schema_schemas::metaschema;

/// Written by hand because the generated `Model` carries `embedding_sync_token`, which the entity hardening script treats as secret-bearing and therefore strips `Debug` from.
/// The embedding tokens and outcome bookkeeping are not needed in log lines.
impl std::fmt::Debug for Model {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EntityEntity")
            .field("id", &self.id)
            .field("workspace_id", &self.workspace_id)
            .field("schema_id", &self.schema_id)
            .field("schema_version", &self.schema_version)
            .field("entity_type", &self.entity_type)
            .field("data", &self.data)
            .field("provenance", &self.provenance)
            .field("created_by", &self.created_by)
            .field("updated_by", &self.updated_by)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
}

pub(crate) use migration::FILL_UNDO_TOKENS;
pub(crate) use migration::fill_defaults;
pub use migration::{drift, migration_dry_run};
pub(crate) use migration::{drift_for_actor, migration_dry_run_for_actor};
pub(crate) use operations::check_entity_quota;
pub(crate) use operations::create_for_actor;
pub(crate) use operations::get_for_actor;
pub(crate) use operations::list_for_actor;
pub(crate) use operations::page_for_actor;
pub(crate) use operations::update_if_token_matches;
pub(crate) use operations::{BulkPatchInput, bulk_patch_for_actor};
pub(crate) use operations::{EntityReadOutcome, get_many_for_actor};
pub(crate) use operations::{SchemaVersion, insert_entity};
pub(crate) use operations::{delete_counting, delete_for_actor, update_for_actor};

pub(crate) async fn workspace_for_actor(
    conn: &impl ConnectionTrait,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<Uuid, YorishiroError> {
    let entity = Entity::find_by_id(id)
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found("resource was not found"))?;
    crate::models::iam::access::check_workspace_target(conn, actor, entity.workspace_id).await
}
pub(crate) use operations::count_including_deleted;
mod cursor;
pub use cursor::{EntityCursor, EntityOrderBy, SortDirection};
pub use operations::{count, create, delete, get, list, update};
pub(crate) use patches::{EntityPatch, patch_each_for_actor};
pub use patches::{EntityPatchFailure, EntityPatchOutcome};
pub use snapshots::undo_job;
pub use snapshots::{delete_snapshot, snapshot};
pub(crate) use validation::resolve_entity_type;
pub use validation::{validate_data, validate_stored_data};

/// Reads a single entity with its embedding-sync token.
pub(crate) async fn get_with_token(
    db: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<EmbeddingSnapshot, DbErr> {
    snapshot_select()
        .filter(Column::Id.eq(entity_id))
        .filter(Column::WorkspaceId.eq(workspace_id))
        .into_model::<EmbeddingSnapshot>()
        .one(db)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(Entity.table_name().to_string()))
}

/// Reads the workspace's entities with their embedding-sync tokens in one snapshot.
pub(crate) async fn workspace_embedding_snapshots(
    db: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Vec<EmbeddingSnapshot>, DbErr> {
    snapshot_select()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .into_model::<EmbeddingSnapshot>()
        .all(db)
        .await
}

fn snapshot_select() -> Select<Entity> {
    Entity::find().select_only().columns([
        Column::Id,
        Column::SchemaId,
        Column::SchemaVersion,
        Column::EntityType,
        Column::Data,
        Column::EmbeddingSyncToken,
    ])
}

/// An entity as the embedding code reads it: the fields it embeds plus the concurrency token.
///
/// `embed_and_write` stores a vector only while the entity still carries this token.
/// The token is not part of `EntityRecord`, so it never reaches an API response.
#[derive(sea_orm::FromQueryResult)]
pub(crate) struct EmbeddingSnapshot {
    pub(crate) id: Uuid,
    pub(crate) schema_id: Uuid,
    pub(crate) schema_version: i32,
    pub(crate) entity_type: String,
    pub(crate) data: Value,
    pub(crate) embedding_sync_token: String,
}

/// Finds every entity in a workspace that has no corresponding embedding row.
pub(crate) async fn missing_embeddings(
    db: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Vec<Uuid>, DbErr> {
    use sea_orm::sea_query::{Alias, Query};
    let embedded = Query::select()
        .column(Alias::new("entity_id"))
        .from(Alias::new(crate::models::entity_embeddings::TABLE))
        .and_where(Expr::col(Alias::new("workspace_id")).eq(workspace_id))
        .to_owned();
    Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .filter(Expr::col(Column::Id).not_in_subquery(embedded))
        .into_tuple::<Uuid>()
        .all(db)
        .await
}

#[loco_rs::prelude::async_trait]
impl ActiveModelBehavior for ActiveModel {
    /// Assigns the id, timestamps and a new sync token, and fences embedding publication when the embedded content changes.
    async fn before_save<C>(self, db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let mut this = self;
        crate::models::stamped::stamp!(this, insert, id);
        this.created_at = crate::db::stamped_created_at(insert, this.created_at);
        this.updated_at = crate::db::stamped_updated_at(this.updated_at);
        if !this.embedding_sync_token.is_set() {
            this.embedding_sync_token = sea_orm::ActiveValue::Set(new_sync_token());
        }
        let content_changed = insert
            || this.data.is_set()
            || this.schema_id.is_set()
            || this.schema_version.is_set()
            || this.entity_type.is_set()
            || this.workspace_id.is_set();
        if content_changed {
            let new_workspace = this.workspace_id.try_as_ref().copied();
            let old_workspace = match (insert, this.id.try_as_ref()) {
                (false, Some(id)) => workspace_of(db, *id).await?,
                _ => None,
            };
            for workspace in old_workspace
                .into_iter()
                .chain(new_workspace.filter(|new| Some(*new) != old_workspace))
            {
                touch_content_revision(db, workspace).await?;
            }
        }
        Ok(this)
    }
}

/// A token that changes with every write, so a reader can tell whether the entity moved since it read it.
pub(crate) fn new_sync_token() -> String {
    crate::db::new_id().to_string()
}

async fn workspace_of(db: &impl ConnectionTrait, id: Uuid) -> Result<Option<Uuid>, DbErr> {
    Entity::find_by_id(id)
        .select_only()
        .column(Column::WorkspaceId)
        .into_tuple::<Uuid>()
        .one(db)
        .await
}

/// Marks the embedded content of a workspace as changed, which makes in-flight embedding publication stale.
pub(crate) async fn touch_content_revision(
    db: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<(), DbErr> {
    use crate::models::_entities::workspace_workspaces::{
        Column as Workspace, Entity as Workspaces,
    };
    Workspaces::update_many()
        .col_expr(
            Workspace::EmbeddingContentRevision,
            Expr::col(Workspace::EmbeddingContentRevision).add(1),
        )
        .filter(Workspace::Id.eq(workspace_id))
        .exec(db)
        .await?;
    Ok(())
}

db_enum! {
    /// How a stored record came to exist: researched, decided, or absent.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ProvenanceOriginKind {
        Researched = "researched",
        Decided = "decided",
        Absent = "absent",
    }
}

/// A scope that was not seen or not checked, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnverifiedScope {
    pub scope: String,
    pub reason: String,
}

/// How far a statement was agreed. A record that states none is read as `unverified`, the weakest.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Authority {
    #[default]
    Unverified,
    Inferred,
    Agreed,
}

/// Whether a record may only be opened, or also acted on. A record that states none may only be opened.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PermittedUse {
    #[default]
    OpenOnly,
    Apply,
}

/// One act of checking a record: who compared it with what, when, and how much of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceCheck {
    pub by: String,
    pub compared_with: String,
    pub at: DateTime<Utc>,
    pub scope: String,
    /// The sentence of the record this check covers, copied from its data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// When an upstream was named, relative to using the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamStated {
    /// Only a plan: it does not count towards independence.
    BeforeUse,
    AfterUse,
}

/// The point the record's material branched off from.
/// Records naming the same name and fingerprint are not independent of each other.
/// It is named when the record is created; an update keeps or drops it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    pub name: String,
    pub fingerprint: String,
    pub stated: UpstreamStated,
}

/// Provenance attached to an entity when callers need to know how far a record can be used and what remains unverified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityProvenance {
    pub origin_kind: ProvenanceOriginKind,
    /// Scope in which the record may be used; omitted when unrestricted or unstated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usable_scope: Option<String>,
    /// Events that should remove or revisit this provenance when they happen.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalidating_events: Vec<String>,
    /// Scopes not seen or not checked, each with its reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_scopes: Vec<UnverifiedScope>,
    /// Carry this with a quotation or summary of the record. Raising it on an update takes a new check.
    #[serde(default)]
    pub authority: Authority,
    /// Raising it to `apply` takes a new check.
    #[serde(default)]
    pub permitted_use: PermittedUse,
    /// Why the record holds that authority; carry it with `authority`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<ProvenanceCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<Upstream>,
}

impl EntityProvenance {
    fn new_checks<'a>(
        &'a self,
        stored: Option<&'a Self>,
    ) -> impl Iterator<Item = &'a ProvenanceCheck> {
        self.checks
            .iter()
            .filter(move |check| stored.is_none_or(|stored| !stored.checks.contains(check)))
    }

    /// Refuses a new check quoting text the record does not hold.
    pub(super) fn require_quotes_in(
        &self,
        data: &Value,
        stored: Option<&Self>,
    ) -> Result<(), YorishiroError> {
        // Membership is looked up only for quoted checks, so a long unquoted history costs nothing here.
        if self
            .checks
            .iter()
            .filter_map(|check| check.quote.as_deref().map(|quote| (check, quote)))
            .filter(|(check, _)| stored.is_none_or(|stored| !stored.checks.contains(check)))
            .all(|(_, quote)| !quote.trim().is_empty() && holds_text(data, quote))
        {
            return Ok(());
        }
        Err(YorishiroError::invalid_input(
            "a check quotes text the record does not hold",
            "copy the sentence from the record's data, or omit quote",
        ))
    }

    /// A new record may state its authority, but `apply` needs a check from the start.
    pub(super) fn require_use_grounds(&self) -> Result<(), YorishiroError> {
        if self.permitted_use == PermittedUse::OpenOnly || !self.checks.is_empty() {
            return Ok(());
        }
        Err(YorishiroError::invalid_input(
            "permitting apply takes an observation",
            "add a check naming who compared the record with what",
        ))
    }

    /// An upstream names where the material came from, so a blank half identifies nothing.
    pub(super) fn require_named_upstream(&self) -> Result<(), YorishiroError> {
        if self.upstream.as_ref().is_none_or(|upstream| {
            !upstream.name.trim().is_empty() && !upstream.fingerprint.trim().is_empty()
        }) {
            return Ok(());
        }
        Err(YorishiroError::invalid_input(
            "an upstream needs a name and a fingerprint",
            "name both, or omit upstream",
        ))
    }

    /// Refuses naming an upstream after the record was made: only a stamp from that time counts towards independence.
    pub(super) fn require_kept_upstream(
        &self,
        stored: Option<&Self>,
    ) -> Result<(), YorishiroError> {
        if self.upstream.is_none()
            || self.upstream.as_ref() == stored.and_then(|stored| stored.upstream.as_ref())
        {
            return Ok(());
        }
        Err(YorishiroError::invalid_input(
            "an upstream is named only when the record is created",
            "keep or omit the stored upstream, or create a new record",
        ))
    }

    /// Refuses a replacement that claims more authority or use than `stored` without a check it did not have.
    pub(super) fn require_grounds_to_replace(
        &self,
        stored: Option<&Self>,
    ) -> Result<(), YorishiroError> {
        let held = stored.map_or_else(Authority::default, |stored| stored.authority);
        let held_use = stored.map_or_else(PermittedUse::default, |stored| stored.permitted_use);
        if (self.authority <= held && self.permitted_use <= held_use)
            || self.new_checks(stored).next().is_some()
        {
            return Ok(());
        }
        Err(YorishiroError::invalid_input(
            "raising provenance authority or permitted use takes a new observation",
            "add a check naming who compared the record with what",
        ))
    }
}

fn holds_text(data: &Value, text: &str) -> bool {
    match data {
        Value::String(value) => value.contains(text),
        Value::Array(values) => values.iter().any(|value| holds_text(value, text)),
        Value::Object(fields) => fields.values().any(|value| holds_text(value, text)),
        _ => false,
    }
}

// `EntityRecord` reads this column directly from query results.
impl sea_orm::TryGetableFromJson for EntityProvenance {}

/// A stored entity.
/// `created_by`/`updated_by` are absent for entities touched by an unattributed access key.
//
// Distinct from the generated `Model` because it excludes `embedding` (stored separately in `entity_embeddings`), so SQLite deserialization does not trip on the PgVector type.
#[derive(Debug, Clone, Serialize, Deserialize, sea_orm::FromQueryResult, schemars::JsonSchema)]
#[serde(remote = "Self")]
#[schemars(transform = describe_read_fields)]
pub struct EntityRecord {
    #[serde(rename = "entity_id")]
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub schema_id: Uuid,
    pub schema_version: i32,
    pub entity_type: String,
    /// The state's version number; imports ignore it and start their own history.
    #[serde(default)]
    pub version: i32,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
    /// Provenance metadata describing origin, usable scope, invalidating events and unseen scopes.
    /// Reads also carry `precedent`, true only for `agreed` authority, and `lapsed_quotes`, the checked sentences the data no longer holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<EntityProvenance>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub created_by: Option<Uuid>,
    pub updated_by: Option<Uuid>,
    /// `lapsed_quotes` taken before `data` was cut down.
    #[serde(skip)]
    #[sea_orm(skip)]
    lapsed_before_trim: Option<Vec<String>>,
}

/// `Serialize` adds these, so the derived schema cannot see them.
fn describe_read_fields(schema: &mut schemars::Schema) {
    let schema = schema.ensure_object();
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.insert(
            "precedent".into(),
            serde_json::json!({"type": "boolean", "readOnly": true}),
        );
        properties.insert(
            "lapsed_quotes".into(),
            serde_json::json!({"type": "array", "items": {"type": "string"}, "readOnly": true}),
        );
    }
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        required.push("precedent".into());
    }
}

impl EntityRecord {
    /// Call before cutting `data` down, so the dropped text is not reported as lapsed.
    pub(crate) fn keep_lapsed_quotes(&mut self) {
        self.lapsed_before_trim = self.lapsed_quotes();
    }

    /// `None` when no check quotes the record or its data was not read, which is not the same as none lapsed.
    fn lapsed_quotes(&self) -> Option<Vec<String>> {
        if self.lapsed_before_trim.is_some() {
            return self.lapsed_before_trim.clone();
        }
        let mut quotes = self
            .provenance
            .iter()
            .flat_map(|provenance| &provenance.checks)
            .filter_map(|check| check.quote.as_deref())
            .peekable();
        if matches!(self.data, Value::Null) || quotes.peek().is_none() {
            return None;
        }
        Some(
            quotes
                .filter(|quote| !holds_text(&self.data, quote))
                .map(str::to_owned)
                .collect(),
        )
    }
}

impl<'de> Deserialize<'de> for EntityRecord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
}

impl Serialize for EntityRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Read<'a> {
            #[serde(flatten, with = "EntityRecord")]
            record: &'a EntityRecord,
            precedent: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            lapsed_quotes: Option<Vec<String>>,
        }
        Read {
            record: self,
            precedent: self
                .provenance
                .as_ref()
                .is_some_and(|provenance| provenance.authority == Authority::Agreed),
            lapsed_quotes: self.lapsed_quotes(),
        }
        .serialize(serializer)
    }
}

impl From<Model> for EntityRecord {
    fn from(row: Model) -> Self {
        Self {
            id: row.id,
            workspace_id: row.workspace_id,
            schema_id: row.schema_id,
            schema_version: row.schema_version,
            entity_type: row.entity_type,
            version: row.version,
            data: row.data,
            provenance: row
                .provenance
                .and_then(|value| serde_json::from_value(value).ok()),
            created_at: row.created_at.into(),
            updated_at: row.updated_at.into(),
            created_by: row.created_by,
            updated_by: row.updated_by,
            lapsed_before_trim: None,
        }
    }
}

pub struct CreateEntityInput {
    pub entity_type: String,
    pub data: Value,
    pub provenance: Option<EntityProvenance>,
}

pub struct UpdateEntityInput {
    pub id: Uuid,
    pub data: Value,
    pub updated_by: Option<Uuid>,
    /// Replaces provenance when present; omitted keeps the stored metadata.
    pub provenance: Option<EntityProvenance>,
    /// The `updated_at` the client read before editing; a mismatch is a conflict, so a stale writer cannot clobber a newer write.
    pub expected_updated_at: Option<DateTime<Utc>>,
}

pub(crate) enum EntityDataUpdate {
    Replace(Value),
    Merge(serde_json::Map<String, Value>),
    /// A merge validated against the active schema version, which the entity then claims.
    MergeIntoActive(serde_json::Map<String, Value>),
}

/// A write that also changes the schema version an entity claims, as fill-defaults and undo do.
pub(crate) struct WriteAtSchemaVersionInput {
    pub(crate) entity_id: Uuid,
    pub(crate) schema_id: Uuid,
    pub(crate) schema_version: i32,
    pub(crate) data: Value,
    /// `NotSet` for a restore that is not a user edit.
    pub(crate) updated_by: sea_orm::ActiveValue<Option<Uuid>>,
    /// The sync token the caller read; a row that moved on since is left alone.
    pub(crate) expected_token: String,
}

#[derive(Default, Clone)]
pub struct ListEntitiesQuery {
    pub entity_type: Option<String>,
    /// JSONB containment filter (`data @> filter`), e.g. `{"status": "active"}`.
    pub filter: Option<Value>,
    /// Restricts results to entities created against this schema version.
    /// Entities keep the version they were written against, so this selects the entities a given version produced, not the ones that would validate against it today.
    pub schema_version: Option<i32>,
    pub omit_data: bool,
    pub due: Option<(String, chrono::NaiveDate)>,
    pub page: crate::models::pagination::ListParams,
    /// The timestamp the listing sorts by; the default is newest created first.
    pub order_by: EntityOrderBy,
    pub direction: SortDirection,
    /// Resumes the listing just past this entity, in the listing's order.
    pub after: Option<EntityCursor>,
    /// Lists delete markers instead of live entities.
    pub deleted: bool,
}

/// One page of a listing, with where the next one starts.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct EntityPage {
    pub items: Vec<EntityRecord>,
    /// How many entities match the filters in all, ignoring the cursor and the page size; present only when `include_total` was set.
    pub total_count: Option<i64>,
    /// Pass this as `cursor` for the next page; absent on the last page.
    pub next_cursor: Option<String>,
}

/// How one entity stands relative to the active version of its schema.
///
/// Entities are migrated lazily, so a schema gaining a version does not rewrite rows written against earlier versions.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct EntityDrift {
    pub entity_id: Uuid,
    pub entity_type: String,
    /// The version this entity was written against.
    pub schema_version: i32,
    /// The newest active version of the same schema.
    pub active_schema_version: i32,
    /// Active-version fields absent from the stored data, independent of the entity's schema version.
    /// Present nulls and invalid types are not classified as absent.
    pub missing_fields: Vec<DriftField>,
}

/// An active-version field absent from stored data.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct DriftField {
    /// Top-level field name, or an RFC 6901 JSON Pointer for a nested field.
    pub name: String,
    /// The field's type in the active version, so a caller can tell what would go there.
    pub r#type: metaschema::FieldTypeName,
    /// Whether the active version marks it required.
    /// A required field an old entity lacks is the case worth surfacing: the entity is valid under its own version and would not be under the current one.
    pub required: bool,
}

/// What a batch migration would find without doing it.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct MigrationDryRun {
    pub schema_name: String,
    /// The version everything would be brought to.
    pub active_version: i32,
    pub total_entities: i64,
    /// Already on the active version.
    /// Nothing to do for these.
    pub current: i64,
    /// On an older version, but missing no required field in existing objects.
    /// This is a presence check, not full active-schema validation of types or constraints.
    pub behind_but_valid: i64,
    /// On an older version and missing at least one field the active version requires.
    /// These are what a batch migration has to fill in.
    pub needs_values: i64,
    /// Per entity type, so an operator can see whether the work is spread or concentrated.
    pub by_entity_type: Vec<DryRunByType>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct DryRunByType {
    pub entity_type: String,
    pub behind: i64,
    pub needs_values: i64,
    /// The required fields those entities lack, so the report names the work rather than only counting it.
    pub missing_required: Vec<String>,
}

/// Result of a fill-defaults operation.
#[derive(Clone, Serialize)]
pub(crate) struct FillDefaultsReport {
    pub schema_name: String,
    pub job_id: Uuid,
    pub entities_updated: i64,
    /// Entities left as they were because the active version would not accept their data even after filling, or because the entity type is gone from it. Moving them would leave a row no later write could save.
    pub entities_skipped: i64,
    pub fields_filled: i64,
    pub updated_tokens: std::collections::BTreeMap<Uuid, String>,
}

/// An entity's data as it stood before something overwrote it.
#[derive(Clone, Serialize, sea_orm::FromQueryResult)]
pub(crate) struct EntitySnapshot {
    pub id: Uuid,
    /// Groups the snapshots taken by one operation, so a batch is undone as a batch.
    pub job_id: Uuid,
    pub entity_id: Uuid,
    pub schema_id: Option<Uuid>,
    pub schema_version: i32,
    pub data: Value,
    pub created_at: DateTime<Utc>,
}

/// What undoing a job put back.
#[derive(Clone, Serialize, schemars::JsonSchema)]
pub struct UndoReport {
    pub job_id: Uuid,
    /// Entities restored to the data they held before.
    pub restored: i64,
    /// Snapshots whose entity no longer exists.
    /// Counted rather than treated as an error: a batch partially undone leaves a workspace in a state nobody chose, and an entity deleted since is not a reason to refuse the rest.
    pub missing: i64,
    /// Entities edited after the fill or whose original fill write cannot be verified.
    pub changed_since_job: i64,
    #[serde(skip)]
    pub(crate) restored_ids: Vec<Uuid>,
    /// Whether the undo compared each record with what the job wrote, so later edits were left alone.
    #[serde(skip)]
    pub(crate) keeps_later_edits: bool,
}
