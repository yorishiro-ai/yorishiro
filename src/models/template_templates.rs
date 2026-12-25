//! CRUD for `template_templates`, the user-contributed schema template library.
//!
//! These are tenant-scoped, DB-backed templates.
//! They run on `ctx.db`, and `template_templates` has no RLS, so every function takes a `tenant_id` and checks visibility explicitly.

use std::collections::BTreeMap;

use crate::error::OptionExt;
pub use crate::models::_entities::template_templates::{ActiveModel, Column, Entity, Model};
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue, Condition, DatabaseConnection, DatabaseTransaction, QueryOrder, QuerySelect,
};
use serde::Serialize;

use crate::error::{ResultExt, YorishiroError};
use crate::models::db_enum::db_enum;
use crate::models::schema_schemas;
use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;

crate::models::stamped::stamped_behavior!(id, created, updated);

/// A row from the tenant's DB-backed template library, with `definition` parsed.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct TemplateRecord {
    #[serde(rename = "template_id")]
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub title: String,
    pub description: Option<String>,
    #[schemars(with = "serde_json::Value")]
    pub definition: MetaSchemaDefinition,
    pub categories: Vec<String>,
    /// The marketplace listing's own description; the listing falls back to `description`.
    pub listing_description: Option<String>,
    /// The marketplace listing's tags; the listing falls back to `categories`.
    pub listing_tags: Vec<String>,
    pub resource_tags: serde_json::Value,
    pub locale: Option<String>,
    pub visibility: TemplateVisibility,
    pub author: Option<String>,
    pub fork_of: Option<Uuid>,
    pub created_by: Option<Uuid>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// A template's categories as the JSON array the `categories` column holds on both backends.
pub(crate) fn string_list_to_json(categories: &[String]) -> serde_json::Value {
    serde_json::Value::Array(
        categories
            .iter()
            .cloned()
            .map(serde_json::Value::String)
            .collect(),
    )
}

/// The category list a `categories` column value holds.
pub(crate) fn string_list_from_json(
    value: serde_json::Value,
) -> Result<Vec<String>, YorishiroError> {
    serde_json::from_value(value).internal()
}

impl TryFrom<Model> for TemplateRecord {
    type Error = YorishiroError;

    fn try_from(model: Model) -> Result<Self, Self::Error> {
        let visibility = TemplateVisibility::from_db_str(&model.visibility).ok_or_else(|| {
            YorishiroError::Internal(
                format!("unknown template visibility: {}", model.visibility).into(),
            )
        })?;
        Ok(Self {
            id: model.id,
            tenant_id: model.tenant_id,
            title: model.title,
            description: model.description,
            definition: serde_json::from_value(model.definition).internal()?,
            categories: string_list_from_json(model.categories)?,
            listing_description: model.listing_description,
            listing_tags: model
                .listing_tags
                .map(string_list_from_json)
                .transpose()?
                .unwrap_or_default(),
            resource_tags: model.resource_tags,
            locale: model.locale,
            visibility,
            author: model.author,
            fork_of: model.fork_of,
            created_by: model.created_by,
            created_at: model.created_at.into(),
            updated_at: model.updated_at.into(),
        })
    }
}

db_enum! {
    #[derive(Debug, Clone, Copy, Eq, PartialEq)]
    pub enum TemplateVisibility {
        Tenant = "tenant",
        /// Reachable by direct link and forkable, but not listed.
        Unlisted = "unlisted",
        Community = "community",
    }
}

impl TemplateVisibility {
    pub fn parse_input(value: &str) -> Result<Self, YorishiroError> {
        Self::from_db_str(value).ok_or_else(|| YorishiroError::ValidationFailed {
            message: format!("unknown visibility '{value}'"),
            details: Vec::new(),
            hint: "use 'tenant' to keep it private, 'unlisted' to share it by link, or 'community' to list it".into(),
        })
    }
}

/// Another tenant's template is visible only once it is community-visible and has a version other than a draft.
/// The row holds the live definition, which with only drafts is unpublished work in progress.
/// The official templates are the exception: they are written complete, so every tenant sees them without a version.
fn visible_to(tenant_id: Uuid) -> Condition {
    use crate::models::_entities::template_versions as version;
    use sea_orm::sea_query::Query;

    let published = Query::select()
        .column(version::Column::TemplateId)
        .from(version::Entity)
        .and_where(version::Column::Status.ne("draft"))
        .to_owned();
    Condition::any()
        .add(Column::TenantId.eq(tenant_id))
        .add(Column::TenantId.eq(OFFICIAL_TENANT_ID))
        .add(
            Condition::all()
                .add(Column::Visibility.eq(TemplateVisibility::Community.as_db_str()))
                .add(Column::Id.in_subquery(published)),
        )
}

/// Lists templates visible to `tenant_id`: its own templates plus any published with community visibility.
pub async fn list_templates(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<TemplateRecord>, YorishiroError> {
    let rows = Entity::find()
        .filter(visible_to(tenant_id))
        .order_by_asc(Column::CreatedAt)
        .order_by_asc(Column::Id)
        .limit(page.limit())
        .offset(page.offset())
        .all(conn)
        .await
        .internal()?;

    rows.into_iter()
        .map(|row| visible_record(row, tenant_id))
        .collect()
}

/// Fetches a single template, allowed when it belongs to `tenant_id` or is community-visible.
pub async fn get_template(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    template_id: Uuid,
) -> Result<TemplateRecord, YorishiroError> {
    let row = Entity::find()
        .filter(Column::Id.eq(template_id))
        .filter(visible_to(tenant_id))
        .one(conn)
        .await
        .internal()?;

    visible_record(
        row.or_not_found(format!("template '{template_id}' was not found"))?,
        tenant_id,
    )
}

fn visible_record(mut row: Model, tenant_id: Uuid) -> Result<TemplateRecord, YorishiroError> {
    if row.tenant_id != tenant_id {
        row.resource_tags = serde_json::json!({});
    }
    row.try_into()
}

/// The tenant that owns the official templates.
/// A fixed id, so every start finds the same row.
pub const OFFICIAL_TENANT_ID: Uuid = crate::models::tenant_tenants::INFRASTRUCTURE_TENANT_ID;

/// Shown as the listing's author.
/// `template_templates.author` is free text, so no user account is needed.
pub(crate) const OFFICIAL_AUTHOR: &str = "Yorishiro";

const OFFICIAL_TENANT_NAME: &str = "Yorishiro Official";

/// An official template as stored: its library row id, title and definition.
pub struct OfficialTemplate {
    pub id: Uuid,
    pub title: String,
    pub definition: serde_json::Value,
}

/// Makes the Official tenant's library match the built-in templates, as community-visible rows.
///
/// Idempotent: the Official tenant and each row are created or refreshed in place.
/// A row no longer built in is deleted with its marketplace versions and reviews; schemas created from it stay.
/// A tenant lists and uses them like any community-visible template.
pub async fn seed_official_library(
    conn: &DatabaseConnection,
) -> Result<Vec<OfficialTemplate>, YorishiroError> {
    ensure_official_tenant(conn).await?;
    let mut seeded = Vec::new();
    for template in crate::data::templates::templates() {
        let definition = serde_json::to_value(&template.definition).internal()?;
        let id = upsert_official(
            conn,
            template.id,
            &template.definition.name,
            template.definition.description.as_deref(),
            &definition,
        )
        .await?;
        seeded.push(OfficialTemplate {
            id,
            title: template.definition.name,
            definition,
        });
    }
    // Detaching origins and deleting the row commit together.
    let txn = crate::db::begin_write(conn).await.internal()?;
    let retired: Vec<Uuid> = Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(Column::TenantId.eq(OFFICIAL_TENANT_ID))
        .filter(Column::Id.is_not_in(seeded.iter().map(|template| template.id)))
        .into_tuple()
        .all(&txn)
        .await
        .internal()?;
    for id in retired {
        match delete_template(&txn, OFFICIAL_TENANT_ID, id).await {
            // Another starting process may have deleted it first.
            Ok(()) | Err(YorishiroError::NotFound { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    txn.commit().await.internal()?;
    Ok(seeded)
}

/// The current built-in official templates already in the library.
pub async fn official_library(
    conn: &impl ConnectionTrait,
) -> Result<Vec<OfficialTemplate>, YorishiroError> {
    let ids: Vec<Uuid> = crate::data::templates::templates()
        .map(|template| template.id)
        .collect();
    let rows = Entity::find()
        .filter(Column::TenantId.eq(OFFICIAL_TENANT_ID))
        .filter(Column::Id.is_in(ids))
        .order_by_asc(Column::Id)
        .all(conn)
        .await
        .internal()?;
    Ok(rows
        .into_iter()
        .map(|row| OfficialTemplate {
            id: row.id,
            title: row.title,
            definition: row.definition,
        })
        .collect())
}

/// Idempotent (`ON CONFLICT DO NOTHING` on the fixed id).
async fn ensure_official_tenant(conn: &impl ConnectionTrait) -> Result<(), YorishiroError> {
    use crate::models::_entities::tenant_tenants;
    use sea_orm::sea_query::OnConflict;

    // Bypasses tenant_tenants::create_tenant: the owner is infrastructure, not subject to the tenant cap.
    let active = tenant_tenants::ActiveModel {
        id: ActiveValue::Set(OFFICIAL_TENANT_ID),
        resource_tags: ActiveValue::Set(
            serde_json::json!({ (crate::models::resource_tags::NAME): OFFICIAL_TENANT_NAME }),
        ),
        ..Default::default()
    };
    let active = ActiveModelBehavior::before_save(active, conn, true)
        .await
        .internal()?;
    tenant_tenants::Entity::insert(active)
        .on_conflict(
            OnConflict::column(tenant_tenants::Column::Id)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(conn)
        .await
        .internal()?;
    Ok(())
}

/// Creates the template row, or refreshes the description and definition of the existing one.
/// `template_templates` is keyed by a fixed UUID in the embedded template.
async fn upsert_official(
    conn: &impl ConnectionTrait,
    id: Uuid,
    title: &str,
    description: Option<&str>,
    definition: &serde_json::Value,
) -> Result<Uuid, YorishiroError> {
    use sea_orm::sea_query::OnConflict;

    let active = ActiveModel {
        id: ActiveValue::Set(id),
        tenant_id: ActiveValue::Set(OFFICIAL_TENANT_ID),
        title: ActiveValue::Set(title.to_string()),
        description: ActiveValue::Set(description.map(str::to_string)),
        definition: ActiveValue::Set(definition.clone()),
        visibility: ActiveValue::Set(TemplateVisibility::Community.as_db_str().to_string()),
        author: ActiveValue::Set(Some(OFFICIAL_AUTHOR.to_string())),
        updated_at: ActiveValue::Set(crate::data::time::now().into()),
        ..Default::default()
    };
    let active = ActiveModelBehavior::before_save(active, conn, true)
        .await
        .internal()?;
    let row = Entity::insert(active)
        .on_conflict(
            OnConflict::column(Column::Id)
                .update_columns([
                    Column::Title,
                    Column::Description,
                    Column::Definition,
                    Column::Visibility,
                    Column::Author,
                    Column::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec_with_returning(conn)
        .await
        .internal()?;
    Ok(row.id)
}

/// Resolves a library template's definition, and the id to record as the schema's origin.
pub(crate) async fn resolve_template_definition(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    template_id: Uuid,
) -> Result<(MetaSchemaDefinition, Uuid), YorishiroError> {
    let template = get_template(conn, tenant_id, template_id).await?;
    Ok((template.definition, template.id))
}

/// Input for creating a new template.
/// `visibility` is not settable here: every template starts as tenant-private.
#[derive(Clone, serde::Deserialize)]
pub(crate) struct CreateTemplateInput {
    pub title: String,
    pub description: Option<String>,
    pub definition: MetaSchemaDefinition,
    #[serde(default)]
    pub categories: Vec<String>,
    pub listing_description: Option<String>,
    #[serde(default)]
    pub listing_tags: Vec<String>,
    pub resource_tags: BTreeMap<String, String>,
    pub locale: Option<String>,
    pub author: Option<String>,
}

/// Input for updating an existing template.
/// Omitted fields leave the existing value unchanged.
#[derive(Clone, serde::Deserialize)]
pub struct UpdateTemplateInput {
    pub title: Option<String>,
    #[serde(default)]
    pub description: crate::dtos::common::NullableUpdate<String>,
    pub definition: Option<MetaSchemaDefinition>,
    pub categories: Option<Vec<String>>,
    #[serde(default)]
    pub listing_description: crate::dtos::common::NullableUpdate<String>,
    pub listing_tags: Option<Vec<String>>,
    pub resource_tags: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub locale: crate::dtos::common::NullableUpdate<String>,
}

pub(crate) async fn create_template(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    created_by: Option<Uuid>,
    input: CreateTemplateInput,
) -> Result<TemplateRecord, YorishiroError> {
    schema_schemas::metaschema::validate_definition(&input.definition)?;
    let definition = serde_json::to_value(&input.definition).internal()?;

    let active = ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        title: ActiveValue::Set(input.title),
        description: ActiveValue::Set(input.description),
        definition: ActiveValue::Set(definition),
        categories: ActiveValue::Set(string_list_to_json(&input.categories)),
        listing_description: ActiveValue::Set(input.listing_description),
        listing_tags: ActiveValue::Set(Some(string_list_to_json(&input.listing_tags))),
        resource_tags: ActiveValue::Set(crate::models::resource_tags::from_map(
            input.resource_tags,
            crate::models::resource_tags::Keys::Exact,
        )?),
        locale: ActiveValue::Set(input.locale),
        author: ActiveValue::Set(input.author),
        visibility: ActiveValue::Set(TemplateVisibility::Tenant.as_db_str().to_string()),
        created_by: ActiveValue::Set(created_by),
        ..Default::default()
    };

    let row = active.insert(conn).await.internal()?;

    row.try_into()
}

pub(crate) async fn list_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<TemplateRecord>, YorishiroError> {
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::ListTemplateLibraryItems,
    )
    .await?;
    list_templates(&txn, actor.tenant_id, page).await
}

pub(crate) async fn get_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<TemplateRecord, YorishiroError> {
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::GetTemplateLibraryItem,
    )
    .await?;
    get_template(&txn, actor.tenant_id, id).await
}

pub(crate) async fn create_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    input: CreateTemplateInput,
) -> Result<TemplateRecord, YorishiroError> {
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::CreateTemplateLibraryItem,
    )
    .await?;
    let template = create_template(&txn, actor.tenant_id, actor.user_id, input).await?;
    txn.commit().await.internal()?;
    Ok(template)
}

/// # Errors
/// Rejects stale or unauthorized credentials and propagates validation and persistence errors.
pub async fn update_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    template_id: Uuid,
    input: UpdateTemplateInput,
) -> Result<TemplateRecord, YorishiroError> {
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::UpdateTemplateLibraryItem,
    )
    .await?;
    let template = update_template(&txn, actor.tenant_id, template_id, input).await?;
    txn.commit().await.internal()?;
    Ok(template)
}

pub(crate) async fn delete_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    template_id: Uuid,
) -> Result<(), YorishiroError> {
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::DeleteTemplateLibraryItem,
    )
    .await?;
    delete_template(&txn, actor.tenant_id, template_id).await?;
    txn.commit().await.internal()
}

pub(crate) async fn fork_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    source_template_id: Uuid,
    title: String,
) -> Result<TemplateRecord, YorishiroError> {
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::ForkTemplateLibraryItem,
    )
    .await?;
    let template = fork_template(
        &txn,
        actor.tenant_id,
        actor.user_id,
        source_template_id,
        title,
    )
    .await?;
    txn.commit().await.internal()?;
    Ok(template)
}

/// Updates a template's editable fields.
/// Only the owning tenant may update its own template (community-visible templates from other tenants are read-only to everyone but their owner).
pub async fn update_template(
    conn: &DatabaseTransaction,
    tenant_id: Uuid,
    template_id: Uuid,
    input: UpdateTemplateInput,
) -> Result<TemplateRecord, YorishiroError> {
    // Publication and merge acknowledgement share this transaction-scoped lock.
    crate::db::lock_for_update(conn, &format!("template-origin:{template_id}"))
        .await
        .internal()?;
    if let Some(definition) = &input.definition {
        schema_schemas::metaschema::validate_definition(definition)?;
    }

    if input.title.is_none()
        && input.description.is_keep()
        && input.definition.is_none()
        && input.categories.is_none()
        && input.listing_description.is_keep()
        && input.listing_tags.is_none()
        && input.resource_tags.is_empty()
        && input.locale.is_keep()
    {
        return get_template(conn, tenant_id, template_id).await;
    }

    let mut existing = Entity::find()
        .filter(Column::Id.eq(template_id))
        .filter(Column::TenantId.eq(tenant_id))
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| {
            YorishiroError::not_found(format!("template '{template_id}' was not found"))
        })?;

    let definition = input
        .definition
        .map(serde_json::to_value)
        .transpose()
        .internal()?;
    let changed_definition = definition.filter(|value| *value != existing.definition);
    let definition_changed = changed_definition.is_some();

    let tags = if input.resource_tags.is_empty() {
        None
    } else {
        crate::models::resource_tags::apply_changes(
            &mut existing.resource_tags,
            input.resource_tags,
            crate::models::resource_tags::Keys::Exact,
        )?;
        Some(std::mem::take(&mut existing.resource_tags))
    };
    let mut active: ActiveModel = existing.into();
    if let Some(tags) = tags {
        active.resource_tags = ActiveValue::Set(tags);
    }
    if let Some(title) = input.title {
        active.title = ActiveValue::Set(title);
    }
    if let crate::dtos::common::NullableUpdate::Replace(description) = input.description {
        active.description = ActiveValue::Set(description);
    }
    if let Some(definition) = changed_definition {
        active.definition = ActiveValue::Set(definition);
    }
    if let Some(categories) = input.categories {
        active.categories = ActiveValue::Set(string_list_to_json(&categories));
    }
    if let crate::dtos::common::NullableUpdate::Replace(description) = input.listing_description {
        active.listing_description = ActiveValue::Set(description);
    }
    if let Some(tags) = input.listing_tags {
        active.listing_tags = ActiveValue::Set(Some(string_list_to_json(&tags)));
    }
    if let crate::dtos::common::NullableUpdate::Replace(locale) = input.locale {
        active.locale = ActiveValue::Set(locale);
    }

    let record = active
        .update(conn)
        .await
        .map_err(|error| match error {
            DbErr::RecordNotFound(_) | DbErr::RecordNotUpdated => {
                YorishiroError::not_found("template was not found")
            }
            error => YorishiroError::Internal(error.into()),
        })?
        .try_into()?;

    // Following schemas learn of the upstream edit through a pending origin mark.
    if definition_changed {
        schema_schemas::notify_upstream_change(conn, template_id).await?;
    }

    Ok(record)
}

/// The advisory lock shared by every holder of a schema version lock and held alone by a template deletion.
/// Both take it before reading or writing any schema row, so a version never inherits a deleted origin and the two cannot deadlock.
/// One key covers all templates: a transaction deleting several would otherwise need them in one order.
pub(crate) const DELETION_LOCK: &str = "template-deletion";

/// Deletes a template.
/// Only the owning tenant may delete it.
pub(crate) async fn delete_template(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    template_id: Uuid,
) -> Result<(), YorishiroError> {
    let owned = Entity::find()
        .filter(Column::Id.eq(template_id))
        .filter(Column::TenantId.eq(tenant_id))
        .one(conn)
        .await
        .internal()?
        .is_some();
    if owned {
        // Waits for schema versions still being created, so that those from this template are detached too.
        crate::db::lock_for_update(conn, DELETION_LOCK)
            .await
            .internal()?;
        schema_schemas::detach_origins(
            conn,
            crate::models::_entities::schema_schemas::Column::OriginTemplateId.eq(template_id),
        )
        .await?;
    }
    let result = Entity::delete_many()
        .filter(Column::Id.eq(template_id))
        .filter(Column::TenantId.eq(tenant_id))
        .exec(conn)
        .await
        .internal()?;

    if result.rows_affected == 0 {
        Err(YorishiroError::not_found(format!(
            "template '{template_id}' was not found"
        )))
    } else {
        Ok(())
    }
}

/// Copies a template (visible to `tenant_id`, i.e. own or community) into a new template owned by `tenant_id`, recording `fork_of` so the lineage is traceable.
pub(crate) async fn fork_template(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    created_by: Option<Uuid>,
    source_template_id: Uuid,
    new_title: String,
) -> Result<TemplateRecord, YorishiroError> {
    let source = get_template(conn, tenant_id, source_template_id).await?;
    let definition = serde_json::to_value(&source.definition).internal()?;

    let active = ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        title: ActiveValue::Set(new_title),
        description: ActiveValue::Set(source.description),
        definition: ActiveValue::Set(definition),
        categories: ActiveValue::Set(string_list_to_json(&source.categories)),
        resource_tags: ActiveValue::Set(serde_json::json!({})),
        locale: ActiveValue::Set(source.locale),
        author: ActiveValue::Set(source.author),
        visibility: ActiveValue::Set(TemplateVisibility::Tenant.as_db_str().to_string()),
        fork_of: ActiveValue::Set(Some(source.id)),
        created_by: ActiveValue::Set(created_by),
        ..Default::default()
    };

    let row = active.insert(conn).await.internal()?;

    row.try_into()
}
