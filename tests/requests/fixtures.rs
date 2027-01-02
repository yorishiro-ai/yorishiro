//! Shared test fixtures for tenant/workspace/owner creation.

use axum::http::StatusCode;
use loco_rs::app::AppContext;
use sea_orm::TransactionTrait;
use uuid::Uuid;
use yorishiro::models::tenancy;

pub(crate) fn basic_authorization(record: &serde_json::Value) -> String {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let pair = &record["credentials"];
    let id = pair["YORISHIRO_ACCESS_KEY_ID"].as_str().unwrap();
    let secret = pair["YORISHIRO_SECRET_ACCESS_KEY"].as_str().unwrap();
    format!("Basic {}", STANDARD.encode(format!("{id}:{secret}")))
}

/// A schema definition to create a schema from: one note type with a title.
pub(crate) fn general_notes() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/general-notes.json"))
        .expect("general-notes fixture")
}

/// A schema definition with projects, tasks and the relations between them.
pub(crate) fn task_management() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/task-management.json"))
        .expect("task-management fixture")
}

/// Sets the tenant workspace cap through the REST operation.
#[cfg(feature = "enterprise")]
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn set_workspace_cap(request: &loco_rs::TestServer, tenant_key: &str, cap: i32) {
    request
        .patch("/api/tenants/current")
        .add_header("Authorization", format!("Bearer {tenant_key}"))
        .json(&serde_json::json!({"max_workspaces": cap}))
        .await
        .assert_status_ok();
}

/// Disables the tenant through the operator operation the `disable_tenant` task runs.
pub(crate) async fn disable_tenant(ctx: &AppContext, tenant_id: Uuid) {
    yorishiro::models::tenant_tenants::retirement::disable_by_operator(
        &ctx.db, tenant_id, tenant_id,
    )
    .await
    .expect("disable the tenant");
}

pub(crate) struct TestTenant {
    pub tenant_id: Uuid,
    pub workspace_id: Uuid,
    pub owner_id: Uuid,
    pub api_key: String,
}

impl TestTenant {
    /// Signs up a tenant with a workspace under unique default names.
    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    pub(crate) async fn new(request: &loco_rs::TestServer, ctx: &AppContext) -> Self {
        Self::create(request, ctx, TenantArgs::default()).await
    }

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    pub(crate) async fn create(
        request: &loco_rs::TestServer,
        _ctx: &AppContext,
        args: TenantArgs,
    ) -> Self {
        let response = request
            .post("/auth/signup")
            .json(&serde_json::json!({
                "email": args.owner_email,
                "password": args.owner_password,
                "resource_tags": {"Name": args.tenant_name},
            }))
            .await;
        response.assert_status(StatusCode::CREATED);
        let account = response.json::<serde_json::Value>();
        let tenant_id =
            serde_json::from_value(account["tenant_id"].clone()).expect("signup tenant ID");
        let owner_id = serde_json::from_value(account["user_id"].clone()).expect("signup owner ID");
        let login = request
            .post("/auth/root/login")
            .json(&serde_json::json!({
                "email": args.owner_email,
                "password": args.owner_password,
            }))
            .await;
        login.assert_status_ok();
        let login = login.json::<serde_json::Value>();
        let bearer = format!(
            "Bearer {}",
            login["access_key"].as_str().expect("login key")
        );
        let workspace = request
            .post("/api/workspaces")
            .add_header("Authorization", &bearer)
            .json(&serde_json::json!({"resource_tags":{"Name":args.workspace_name}}))
            .await;
        workspace.assert_status(StatusCode::CREATED);
        let workspace_id: Uuid =
            serde_json::from_value(workspace.json::<serde_json::Value>()["workspace_id"].clone())
                .expect("workspace ID");
        let api_key = login["access_key"].as_str().expect("login key").to_owned();
        Self {
            tenant_id,
            workspace_id,
            owner_id,
            api_key,
        }
    }
}

/// A tenant member created through the REST user operation.
pub(crate) struct CreatedMember {
    pub id: Uuid,
    pub user_name: String,
}

/// Creates a tenant member through `POST /api/users`, the only way a member joins an existing tenant.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn create_member(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    tenant_id: Uuid,
    label: &str,
) -> CreatedMember {
    let root_key = issue_login(&ctx.db, tenant_id, None).await.plaintext;
    let user_name = format!("{label}-{}", Uuid::new_v4().simple());
    let response = request
        .post("/api/users")
        .add_header("Authorization", format!("Bearer {root_key}"))
        .json(&serde_json::json!({"user_name": user_name, "password": "hunter2-hunter2"}))
        .await;
    response.assert_status(StatusCode::CREATED);
    CreatedMember {
        id: uuid(&response.json::<serde_json::Value>()["user_id"]),
        user_name,
    }
}

/// Attaches a managed policy to a user through the REST attachment operation, as the tenant root.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn attach_managed_policy(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    tenant_id: Uuid,
    user_id: Uuid,
    name: &str,
) {
    let root_key = issue_login(&ctx.db, tenant_id, None).await.plaintext;
    let policy_id =
        yorishiro::models::iam::builtin::managed_policy_id(name).expect("a managed policy name");
    request
        .put(&format!("/api/users/{user_id}/policies/{policy_id}"))
        .add_header("Authorization", format!("Bearer {root_key}"))
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn create_iam_administrator(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    tenant_id: Uuid,
) -> Uuid {
    let user = create_member(request, ctx, tenant_id, "administrator").await;
    attach_managed_policy(request, ctx, tenant_id, user.id, "AdministratorAccess").await;
    user.id
}

/// A tenant member who holds only the managed `ReadOnlyAccess` policy: it reads, and every write is denied by IAM.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn create_iam_reader(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    tenant_id: Uuid,
) -> Uuid {
    let user = create_member(request, ctx, tenant_id, "reader").await;
    attach_managed_policy(request, ctx, tenant_id, user.id, "ReadOnlyAccess").await;
    user.id
}

/// A key of a tenant member who holds no IAM policy, so every action is denied.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn issue_member_key(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    tenant_id: Uuid,
) -> String {
    let user = create_member(request, ctx, tenant_id, "member").await;
    issue_tenant_key(ctx, tenant_id, user.id).await
}

/// Arguments for shared tenant/workspace/owner setup.
pub(crate) struct TenantArgs {
    /// Tenant name. Defaults to a unique name.
    pub tenant_name: String,
    /// Workspace name. Defaults to a unique name.
    pub workspace_name: String,
    /// Owner email. Defaults to a unique address.
    pub owner_email: String,
    /// Owner password. Defaults to `"hunter2-hunter2"`.
    pub owner_password: String,
}

impl Default for TenantArgs {
    fn default() -> Self {
        Self {
            tenant_name: format!("tenant-{}", Uuid::new_v4().simple()),
            workspace_name: format!("workspace-{}", Uuid::new_v4().simple()),
            owner_email: unique_email("owner"),
            owner_password: "hunter2-hunter2".into(),
        }
    }
}

/// Issue an access key for an existing user.
pub(crate) async fn issue_access_key(
    ctx: &AppContext,
    workspace_id: Uuid,
    user_id: Uuid,
) -> String {
    create_key(&ctx.db, workspace_id, Some(user_id))
        .await
        .expect("issue access key")
        .plaintext
}

pub(crate) async fn issue_tenant_key(ctx: &AppContext, tenant_id: Uuid, user_id: Uuid) -> String {
    issue_login(&ctx.db, tenant_id, Some(user_id))
        .await
        .plaintext
}

/// Revokes a key through the operation `DELETE /api/access-keys/{id}` runs, acting as its tenant's root.
pub(crate) async fn revoke_key(ctx: &AppContext, key_id: Uuid) {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    // Revoke the row directly: sessions are not managed through the access-key API.
    let key = yorishiro::models::access_keys::Entity::find_by_id(key_id)
        .one(&ctx.db)
        .await
        .expect("read the key")
        .expect("the key exists");
    let mut active: yorishiro::models::access_keys::ActiveModel = key.into();
    active.revoked_at = Set(Some(chrono::Utc::now().fixed_offset()));
    active.update(&ctx.db).await.expect("revoke the key");
}

/// Issues a key the way a login does. Every production key belongs to a user, so `None` means the tenant's root user.
pub(crate) async fn issue_login(
    db: &sea_orm::DatabaseConnection,
    tenant_id: Uuid,
    user_id: Option<Uuid>,
) -> yorishiro::models::access_keys::CreatedTenantAccessKey {
    try_issue_login(db, tenant_id, user_id)
        .await
        .expect("issue a login key")
}

pub(crate) async fn try_issue_login(
    db: &sea_orm::DatabaseConnection,
    tenant_id: Uuid,
    user_id: Option<Uuid>,
) -> Result<yorishiro::models::access_keys::CreatedTenantAccessKey, yorishiro::YorishiroError> {
    use sea_orm::EntityTrait;
    let user_id = match user_id {
        Some(user_id) => user_id,
        None => {
            yorishiro::models::iam_tenant_roots::Entity::find_by_id(tenant_id)
                .one(db)
                .await
                .expect("read the tenant root")
                .expect("the tenant has a root user")
                .user_id
        }
    };
    tenancy::issue_login_key(db, user_id, None, Some(tenant_id))
        .await
        .map(|issued| issued.0)
}

/// Installs a licence for `plan` that stays valid for an hour.
#[cfg(feature = "enterprise")]
pub(crate) fn install_licence(ctx: &AppContext, plan: &str) {
    use std::sync::Arc;
    use yorishiro::edition::ee::controllers::middleware::edition::{LicenceClaims, LicenceState};
    ctx.shared_store
        .insert(Arc::new(LicenceState::licensed(LicenceClaims {
            sub: "test".into(),
            plan: plan.into(),
            exp: chrono::Utc::now().timestamp() + 3600,
        })));
}

/// An email address no other test in the same database uses.
pub(crate) fn unique_email(prefix: &str) -> String {
    format!("{prefix}-{}@example.com", Uuid::new_v4().simple())
}

/// A one-field `note` schema definition named `name`; `embedded` marks its title for embedding.
pub(crate) fn note_schema(name: &str, embedded: bool) -> serde_json::Value {
    let mut title = serde_json::json!({"type": "string", "required": true});
    if embedded {
        title["x-embed"] = true.into();
    }
    serde_json::json!({
        "name": name,
        "entity_types": {"note": {"fields": {"title": title}}}
    })
}

/// Waits until a session holds (`granted`) or queues for (`!granted`) the advisory lock named `fence`.
/// PostgreSQL only: it reads `pg_locks`.
pub(crate) async fn wait_for_membership_lock(
    db: &sea_orm::DatabaseConnection,
    fence: &str,
    granted: bool,
) {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    super::jobs::wait_until(
        "the membership fence holder or waiter",
        std::time::Duration::from_secs(20),
        || async {
            let row = db
                .query_one_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND granted = $2 AND classid::bigint = ((hashtextextended($1, 0) >> 32) & 4294967295) AND objid::bigint = (hashtextextended($1, 0) & 4294967295) AND objsubid = 1) AS observed",
                    [fence.into(), granted.into()],
                ))
                .await
                .unwrap()
                .unwrap();
            row.try_get::<bool>("", "observed").unwrap().then_some(())
        },
    )
    .await;
}

/// Creates a workspace under `tenant_id` and commits it.
pub(crate) async fn create_workspace(
    ctx: &AppContext,
    tenant_id: Uuid,
    name: &str,
) -> yorishiro::models::_entities::workspace_workspaces::Model {
    let txn = ctx.db.begin().await.expect("begin workspace creation");
    let workspace = tenancy::create_workspace(&txn, tenant_id, name, None)
        .await
        .expect("create workspace");
    txn.commit().await.expect("commit workspace creation");
    workspace
}

/// Creates a workspace named `default` through the REST API and returns its ID.
#[expect(
    clippy::future_not_send,
    reason = "the request harness uses thread-local HTTP futures"
)]
pub(crate) async fn rest_create_workspace(request: &loco_rs::TestServer, api_key: &str) -> Uuid {
    let response = request
        .post("/api/workspaces")
        .add_header("Authorization", format!("Bearer {api_key}"))
        .json(&serde_json::json!({"resource_tags":{"Name":"default"}}))
        .await;
    response.assert_status(StatusCode::CREATED);
    uuid(&response.json::<serde_json::Value>()["workspace_id"])
}

/// Creates a schema through `POST /api/schemas` and returns the response body.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn create_schema(
    request: &loco_rs::TestServer,
    authorization: &str,
    definition: &serde_json::Value,
) -> serde_json::Value {
    create(request, "/api/schemas", authorization, definition).await
}

/// Creates an entity through `POST /api/entities` and returns the response body.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn create_entity(
    request: &loco_rs::TestServer,
    authorization: &str,
    record: &serde_json::Value,
) -> serde_json::Value {
    create(request, "/api/entities", authorization, record).await
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn create(
    request: &loco_rs::TestServer,
    path: &str,
    authorization: &str,
    body: &serde_json::Value,
) -> serde_json::Value {
    let response = request
        .post(path)
        .add_header("Authorization", authorization)
        .json(body)
        .await;
    response.assert_status(StatusCode::CREATED);
    response.json()
}

/// The UUID a JSON string field carries.
pub(crate) fn uuid(value: &serde_json::Value) -> Uuid {
    value
        .as_str()
        .and_then(|id| id.parse().ok())
        .unwrap_or_else(|| panic!("not a UUID: {value}"))
}

/// Creates an entity through the model, without provenance or an acting user.
pub(crate) async fn insert_entity(
    db: &impl sea_orm::ConnectionTrait,
    workspace_id: Uuid,
    entity_type: &str,
    data: serde_json::Value,
) -> Result<yorishiro::models::entity_entities::EntityRecord, yorishiro::YorishiroError> {
    use yorishiro::models::entity_entities;
    let input = entity_entities::CreateEntityInput {
        provenance: None,
        entity_type: entity_type.into(),
        data,
    };
    entity_entities::create(db, workspace_id, input, None).await
}

/// The arguments of an embedding sync delivery for the shared worker class.
pub(crate) fn shared_sync_args(
    workspace_id: Uuid,
    entity_id: Uuid,
) -> yorishiro::workers::embedding_sync::EmbeddingSyncArgs {
    yorishiro::workers::embedding_sync::EmbeddingSyncArgs {
        lifecycle_id: None,
        workspace_id,
        entity_id,
        worker_class: yorishiro::workers::embedding_sync::WorkerClass::Shared,
    }
}

/// Renames a table, for tests that inject a fault by hiding it from the code under test.
pub(crate) async fn rename_table(db: &sea_orm::DatabaseConnection, from: &str, to: &str) {
    use sea_orm::{
        ConnectionTrait,
        sea_query::{Alias, Table},
    };
    db.execute(
        &Table::rename()
            .table(Alias::new(from), Alias::new(to))
            .to_owned(),
    )
    .await
    .unwrap_or_else(|error| panic!("rename {from} to {to}: {error}"));
}

/// A policy document with one statement.
pub(crate) fn policy_document(
    effect: &str,
    actions: &[&str],
    resources: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [{"Effect": effect, "Action": actions, "Resource": resources}],
    })
}

pub(crate) fn tenant_yrn(tenant_id: Uuid) -> String {
    yorishiro::models::iam::policy::Resource::Tenant { tenant_id }.yrn()
}

pub(crate) fn workspace_yrn(tenant_id: Uuid, workspace_id: Uuid) -> String {
    yorishiro::models::iam::policy::Resource::Workspace {
        tenant_id,
        workspace_id,
    }
    .yrn()
}

/// Creates a policy through the REST API and returns its id.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn create_policy(
    request: &loco_rs::TestServer,
    authorization: &str,
    name: &str,
    document: &serde_json::Value,
) -> String {
    let response = request
        .post("/api/policies")
        .add_header("Authorization", authorization)
        .json(&serde_json::json!({"name": name, "document": document}))
        .await;
    response.assert_status(StatusCode::CREATED);
    response.json::<serde_json::Value>()["policy_id"]
        .as_str()
        .expect("policy id")
        .to_owned()
}

/// Gives a policy a new document: adds a version as the default and deletes the previous default.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn replace_policy_document(
    request: &loco_rs::TestServer,
    authorization: &str,
    policy_id: &str,
    document: &serde_json::Value,
) {
    let current = request
        .get(&format!("/api/policies/{policy_id}"))
        .add_header("Authorization", authorization)
        .await;
    current.assert_status_ok();
    let previous = current.json::<serde_json::Value>()["default_version_id"]
        .as_str()
        .expect("default version id")
        .to_owned();
    request
        .post(&format!("/api/policies/{policy_id}/versions"))
        .add_header("Authorization", authorization)
        .json(&serde_json::json!({"document": document, "set_as_default": true}))
        .await
        .assert_status(StatusCode::CREATED);
    request
        .delete(&format!("/api/policies/{policy_id}/versions/{previous}"))
        .add_header("Authorization", authorization)
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

/// Issues an access key for the tenant that owns `workspace_id`.
pub(crate) async fn create_key(
    db: &sea_orm::DatabaseConnection,
    workspace_id: Uuid,
    user_id: Option<Uuid>,
) -> Result<yorishiro::models::access_keys::CreatedTenantAccessKey, yorishiro::YorishiroError> {
    use sea_orm::EntityTrait;
    let tenant_id = yorishiro::models::workspace_workspaces::Entity::find_by_id(workspace_id)
        .one(db)
        .await
        .map_err(|error| yorishiro::YorishiroError::Internal(error.into()))?
        .ok_or_else(|| yorishiro::YorishiroError::not_found("workspace not found"))?
        .tenant_id;
    try_issue_login(db, tenant_id, user_id).await
}

/// Another tenant's community template with a stable version, written directly as a licensed Enterprise deployment would have left it.
pub(crate) async fn foreign_community_template(ctx: &AppContext) -> Uuid {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    use yorishiro::models::_entities::{template_templates, template_versions, tenant_tenants};

    let tenant = tenant_tenants::ActiveModel {
        resource_tags: Set(serde_json::json!({})),
        ..Default::default()
    }
    .insert(&ctx.db)
    .await
    .unwrap();
    let definition = note_schema("foreign-template", false);
    let template = template_templates::ActiveModel {
        tenant_id: Set(tenant.id),
        title: Set("foreign-template".into()),
        definition: Set(definition.clone()),
        visibility: Set("community".into()),
        ..Default::default()
    }
    .insert(&ctx.db)
    .await
    .unwrap();
    template_versions::ActiveModel {
        template_id: Set(template.id),
        version: Set(1),
        definition: Set(definition),
        status: Set("stable".into()),
        ..Default::default()
    }
    .insert(&ctx.db)
    .await
    .unwrap();
    template.id
}

/// Whether REST and MCP list, read, fork and instantiate `template` for the caller, or refuse all four.
#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
pub(crate) async fn assert_template_shared(
    request: &loco_rs::TestServer,
    api_key: &str,
    template: Uuid,
    shared: bool,
) {
    use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
    use axum::http::StatusCode;
    use serde_json::json;

    let auth = format!("Bearer {api_key}");
    let id = template.to_string();
    let listed = request
        .get("/api/template-library?limit=200")
        .add_header("Authorization", &auth)
        .await;
    listed.assert_status_ok();
    // A fork names its source in `fork_of`, so only a listed `template_id` counts.
    let entry = format!("\"template_id\":\"{id}\"");
    assert_eq!(listed.text().contains(&entry), shared, "{}", listed.text());
    let read = request
        .get(&format!("/api/template-library/{id}"))
        .add_header("Authorization", &auth)
        .await;
    let expected = |ok| {
        if shared { ok } else { StatusCode::NOT_FOUND }
    };
    assert_eq!(
        read.status_code(),
        expected(StatusCode::OK),
        "{}",
        read.text()
    );
    let forked = request
        .post(&format!("/api/template-library/{id}/fork"))
        .add_header("Authorization", &auth)
        .json(&json!({"title": format!("rest-{shared}")}))
        .await;
    assert_eq!(
        forked.status_code(),
        expected(StatusCode::CREATED),
        "{}",
        forked.text()
    );
    let created = request
        .post("/api/schemas")
        .add_header("Authorization", &auth)
        .json(&json!({"template_id": id}))
        .await;
    assert_eq!(
        created.status_code(),
        expected(StatusCode::CREATED),
        "{}",
        created.text()
    );

    let session = initialize(request, api_key).await;
    let listed = call_tool(
        request,
        &session,
        api_key,
        "list_template_library_items",
        json!({"limit": 200}),
    )
    .await;
    assert_eq!(
        tool_result_json(&listed).to_string().contains(&entry),
        shared,
        "{listed}"
    );
    for (tool, arguments) in [
        ("get_template_library_item", json!({"template_id": id})),
        (
            "fork_template_library_item",
            json!({"template_id": id, "title": format!("mcp-{shared}")}),
        ),
        ("create_schema", json!({"template_id": id})),
    ] {
        let response = call_tool(request, &session, api_key, tool, arguments).await;
        assert_eq!(
            response["result"]["isError"] != true && response.get("error").is_none(),
            shared,
            "{tool}: {response}"
        );
    }
}
