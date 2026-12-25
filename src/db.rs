//! Separate identity and tenant pools isolate PostgreSQL session state.
//!
//! `SeaORM` installs per-connection role and release callbacks.
//! RLS session state cannot cross control-plane and tenant operations.
//!
//! Requests reach the database through `TenantDb::begin_for_workspace`, whose returned `DatabaseTransaction` carries both the entity API and raw SQL the entity layer can't express (JSONB containment, pgvector search, advisory locks).
use crate::error::OptionExt;
use sea_orm::sqlx::PgPool;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, TransactionTrait};
use sqlite_vec::sqlite3_vec_init;
use uuid::Uuid;

pub(crate) mod dialect;
/// Acquires a PostgreSQL session lock on a detached connection.
/// Dropping the connection ends the session instead of returning a locked session to the pool.
pub(crate) async fn postgres_session_lock(
    pool: &PgPool,
    key: &str,
    wait: bool,
) -> Result<Option<sea_orm::sqlx::PgConnection>, sea_orm::sqlx::Error> {
    let mut conn = pool.acquire().await?.detach();
    // The lock is held by this detached connection, which SeaORM cannot take, so the statement is built with `sea-query` and run on `sqlx`.
    // `sea-query` writes the key as an escaped literal.
    let function = if wait {
        "pg_advisory_lock"
    } else {
        "pg_try_advisory_lock"
    };
    let lock = select_calls([])
        .expr_as(call(function, [lock_key(key)]), "locked")
        .to_owned();
    let sql = lock.to_string(sea_orm::sea_query::PostgresQueryBuilder);
    if wait {
        sea_orm::sqlx::raw_sql(sea_orm::sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await?;
    } else if !sea_orm::sqlx::query_scalar::<_, bool>(sea_orm::sqlx::AssertSqlSafe(sql))
        .fetch_one(&mut conn)
        .await?
    {
        return Ok(None);
    }
    Ok(Some(conn))
}

pub(crate) fn postgres_pool(db: &DatabaseConnection) -> Option<&PgPool> {
    is_postgres(db).then(|| db.get_postgres_connection_pool())
}

pub(crate) fn reindex_lock_pool(
    ctx: &loco_rs::app::AppContext,
) -> Result<Option<PgPool>, crate::YorishiroError> {
    if is_sqlite(&ctx.db) {
        return Ok(None);
    }
    Ok(Some(DbHandle::of(ctx)?.tenant.pool().clone()))
}

/// Every backend decision outside this module asks through these, so there is one place that names the backends.
pub(crate) fn is_sqlite(conn: &impl ConnectionTrait) -> bool {
    conn.get_database_backend() == sea_orm::DatabaseBackend::Sqlite
}

pub(crate) fn is_postgres(conn: &impl ConnectionTrait) -> bool {
    conn.get_database_backend() == sea_orm::DatabaseBackend::Postgres
}

/// PostgreSQL hides the IAM tables from the tenant pool, so the check runs in its own write transaction on the identity pool, which the caller keeps open until the workspace mutation commits.
/// SQLite has one pool and no row-level security: the caller's own transaction is the one to check in, so there is none to open.
pub(crate) async fn begin_authorization(
    db: &DatabaseConnection,
) -> Result<Option<DatabaseTransaction>, DbErr> {
    if is_postgres(db) {
        Ok(Some(begin_write(db).await?))
    } else {
        Ok(None)
    }
}

fn connection_options(config: &loco_rs::config::Database) -> sea_orm::ConnectOptions {
    let mut options = sea_orm::ConnectOptions::new(&config.uri);
    options
        .max_connections(config.max_connections)
        .min_connections(config.min_connections)
        .connect_timeout(std::time::Duration::from_millis(config.connect_timeout))
        .idle_timeout(std::time::Duration::from_millis(config.idle_timeout))
        .sqlx_logging(config.enable_logging);
    if let Some(timeout) = config.acquire_timeout {
        options.acquire_timeout(std::time::Duration::from_millis(timeout));
    }
    options
}

/// The identity pool is Loco's own pool; it connects as the migration role for control-plane access (signup, setup, the admin CLI).
pub(crate) async fn install_pools(ctx: &loco_rs::app::AppContext) -> loco_rs::Result<()> {
    let tenant = TenantDb::connect(&ctx.config.database)
        .await
        .map_err(|e| loco_rs::Error::Message(format!("failed to build tenant pool: {e}")))?;
    let identity = ctx.db.get_postgres_connection_pool().clone();
    ctx.shared_store.insert(DbHandle { tenant, identity });
    Ok(())
}

/// `after_connect` assumes `yorishiro_app` once per physical connection; `after_release` clears the tenant and workspace settings before the connection returns to the pool.
fn tenant_session_options(options: &mut sea_orm::ConnectOptions) {
    options.map_sqlx_postgres_pool_opts(|pool| {
        // Raw SQL: SET ROLE and RESET are session primitives for RLS; SeaORM has no form for them.
        pool.after_connect(|conn, _meta| {
            Box::pin(async move {
                sea_orm::sqlx::query("SET ROLE yorishiro_app")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .after_release(|conn, _meta| {
            Box::pin(async move {
                sea_orm::sqlx::raw_sql("RESET app.current_tenant; RESET app.current_workspace")
                    .execute(conn)
                    .await?;
                Ok(true)
            })
        })
    });
}

pub(crate) async fn active_connections(pool: &PgPool) -> Result<i64, crate::YorishiroError> {
    use crate::error::ResultExt;

    use sea_orm::sea_query::{Alias, Asterisk, Expr, ExprTrait, Func, Query};
    let query = Query::select()
        .expr(Func::count(Expr::col(Asterisk)))
        .from(Alias::new("pg_stat_activity"))
        .and_where(Expr::col(Alias::new("datname")).eq(Func::cust(Alias::new("current_database"))))
        .and_where(Expr::col(Alias::new("state")).eq("active"))
        .to_owned();
    let db = sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool.clone());
    db.query_one_raw(db.get_database_backend().build(&query))
        .await
        .internal()?
        .or_internal("activity count returned no row")?
        .try_get_by_index(0)
        .internal()
}

/// Written out value by value, so the bytes are little-endian on every host rather than whatever order the host happens to use.
#[must_use]
pub fn sqlite_vec_blob(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// The CLI creates its context before dispatching subcommands, so registration cannot wait for a hook.
///
/// The configured-zone timestamp function is installed separately per app-pool connection.
pub fn register_sqlite_extensions() {
    use std::mem::transmute;

    // A direct dependency on SQLx's SQLite library keeps extension registration on the same engine as application connections.
    use libsqlite3_sys::sqlite3_auto_extension;

    static REGISTER: std::sync::Once = std::sync::Once::new();
    #[expect(
        clippy::missing_transmute_annotations,
        reason = "SQLite registers the destructor through a C function pointer type"
    )]
    // SAFETY: sqlite-vec exports the SQLite extension entry-point ABI, and Once registers it before any application connection opens.
    REGISTER.call_once(|| unsafe {
        sqlite3_auto_extension(Some(transmute::<*const (), _>(
            sqlite3_vec_init as *const (),
        )));
    });
}

#[derive(Clone)]
pub struct TenantDb {
    pool: PgPool,
    orm: DatabaseConnection,
}

impl TenantDb {
    /// `after_connect` issues `SET ROLE` once per physical connection, so every query runs as `yorishiro_app`, which cannot bypass RLS; a failure to assume that role fails the connection rather than falling back to the connecting role.
    /// `after_release` resets the GUCs before a connection returns to the pool, covering `acquire_for_workspace`'s use outside any transaction.
    ///
    /// `connect_lazy`, not eager connect: `Hooks::after_context` runs before migrations create `yorishiro_app`.
    pub(crate) async fn connect(
        config: &loco_rs::config::Database,
    ) -> Result<Self, sea_orm::sqlx::Error> {
        let mut options = connection_options(config);
        options.connect_lazy(true);
        tenant_session_options(&mut options);
        let connection = sea_orm::Database::connect(options)
            .await
            .map_err(|error| sea_orm::sqlx::Error::Protocol(error.to_string()))?;
        let pool = connection.get_postgres_connection_pool().clone();
        let orm = sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool.clone());
        Ok(Self { pool, orm })
    }

    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Begins a transaction scoped to `tenant_id`/`workspace_id`: the unit of work for one RLS-scoped request.
    /// `app.current_tenant`/`app.current_workspace` are set transaction-locally (`set_config(..., true)`), so Postgres RLS policies see them for every statement run on the returned transaction, entity API and raw SQL alike, and they disappear automatically at commit or rollback.
    ///
    /// The caller owns the transaction's lifetime: a write handler must call `txn.commit().await` explicitly, or every write in it is silently discarded when the transaction drops.
    pub async fn begin_for_workspace(
        &self,
        tenant_id: Uuid,
        workspace_id: Uuid,
    ) -> Result<DatabaseTransaction, DbErr> {
        self.begin_for_workspace_with_isolation(tenant_id, workspace_id, None)
            .await
    }

    async fn begin_for_workspace_with_isolation(
        &self,
        tenant_id: Uuid,
        workspace_id: Uuid,
        isolation: Option<sea_orm::IsolationLevel>,
    ) -> Result<DatabaseTransaction, DbErr> {
        let txn = self.orm.begin_with_config(isolation, None).await?;
        set_workspace_scope(&txn, tenant_id, workspace_id).await?;

        Ok(txn)
    }

    /// `is_local=false` (session-level) is required here: this runs outside an explicit transaction, so `true` would discard the setting when the implicit single-statement transaction ends, leaving later queries on the connection unscoped.
    pub async fn acquire_for_workspace(
        &self,
        tenant_id: Uuid,
        workspace_id: Uuid,
    ) -> Result<sea_orm::sqlx::pool::PoolConnection<sea_orm::sqlx::Postgres>, sea_orm::sqlx::Error>
    {
        let mut conn = self.pool.acquire().await?;

        scope_session(&mut conn, tenant_id, &workspace_id.to_string()).await?;
        Ok(conn)
    }

    pub(crate) async fn acquire_for_tenant(
        &self,
        tenant_id: Uuid,
    ) -> Result<sea_orm::sqlx::pool::PoolConnection<sea_orm::sqlx::Postgres>, sea_orm::sqlx::Error>
    {
        let mut conn = self.pool.acquire().await?;
        scope_session(&mut conn, tenant_id, "").await?;
        Ok(conn)
    }
}

/// Sets the session-level RLS variables on a pooled connection that `SeaORM` cannot take, so the statement is built with `sea-query` and run on `sqlx`.
/// An empty workspace means a tenant without a selected workspace.
async fn scope_session(
    conn: &mut sea_orm::sqlx::PgConnection,
    tenant_id: Uuid,
    workspace: &str,
) -> Result<(), sea_orm::sqlx::Error> {
    use sea_orm::sea_query::{Expr, PostgresQueryBuilder};

    let setting = |name: &str, value: String| {
        call(
            "set_config",
            [Expr::val(name), Expr::val(value), Expr::val(false)],
        )
    };
    let scope = select_calls([
        setting("app.current_tenant", tenant_id.to_string()),
        setting("app.current_workspace", workspace.to_owned()),
    ]);
    sea_orm::sqlx::raw_sql(sea_orm::sqlx::AssertSqlSafe(
        scope.to_string(PostgresQueryBuilder),
    ))
    .execute(conn)
    .await?;
    Ok(())
}

/// It sets the transaction-local `app.current_tenant` and `app.current_workspace`.
/// `set_config` is a function call, so the statement is an ordinary `SELECT` built with `sea-query`.
pub async fn set_workspace_scope(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    workspace_id: Uuid,
) -> Result<(), DbErr> {
    let scope = sea_orm::sea_query::Query::select()
        .expr(set_local("app.current_tenant", tenant_id.to_string()))
        .expr(set_local("app.current_workspace", workspace_id.to_string()))
        .to_owned();
    txn.execute_raw(sea_orm::DatabaseBackend::Postgres.build(&scope))
        .await?;
    Ok(())
}

/// A `SELECT` of PostgreSQL function calls, such as `set_config` or an advisory lock.
/// A function call has no `SeaORM` entity form, so the statement is built with `sea-query` and its arguments are bound.
pub(crate) fn select_calls(
    calls: impl IntoIterator<Item = sea_orm::sea_query::SimpleExpr>,
) -> sea_orm::sea_query::SelectStatement {
    let mut select = sea_orm::sea_query::Query::select();
    for call in calls {
        select.expr(call);
    }
    select
}

/// `name(args...)` as an expression.
pub(crate) fn call<const N: usize>(
    name: &str,
    args: [sea_orm::sea_query::SimpleExpr; N],
) -> sea_orm::sea_query::SimpleExpr {
    sea_orm::sea_query::Func::cust(sea_orm::sea_query::Alias::new(name))
        .args(args)
        .into()
}

/// The advisory lock key as the 64-bit integer PostgreSQL's lock functions take.
fn lock_key(key: &str) -> sea_orm::sea_query::SimpleExpr {
    use sea_orm::sea_query::Expr;
    call("hashtextextended", [Expr::val(key), Expr::val(0)])
}

fn set_local(name: &str, value: String) -> sea_orm::sea_query::SimpleExpr {
    use sea_orm::sea_query::{Alias, Expr, Func};

    Func::cust(Alias::new("set_config"))
        .args([Expr::val(name), Expr::val(value), Expr::val(true)])
        .into()
}

/// PostgreSQL scopes it to the tenant and workspace through the tenant pool, so row-level security applies.
///
/// SQLite has no row-level security and one tenant, so the transaction runs on the application connection.
pub async fn begin_workspace(
    ctx: &loco_rs::app::AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
) -> Result<DatabaseTransaction, crate::YorishiroError> {
    begin_workspace_with_isolation(ctx, tenant_id, workspace_id, None).await
}

pub(crate) async fn begin_workspace_with_isolation(
    ctx: &loco_rs::app::AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
    isolation: Option<sea_orm::IsolationLevel>,
) -> Result<DatabaseTransaction, crate::YorishiroError> {
    use crate::error::ResultExt;

    if is_sqlite(&ctx.db) {
        return ctx.db.begin().await.internal();
    }
    let handle = DbHandle::of(ctx)?;
    handle
        .tenant
        .begin_for_workspace_with_isolation(tenant_id, workspace_id, isolation)
        .await
        .internal()
}

pub(crate) async fn begin_workspace_list(
    ctx: &loco_rs::app::AppContext,
    tenant_id: Uuid,
    workspaces: &[Uuid],
) -> Result<DatabaseTransaction, crate::YorishiroError> {
    begin_workspace_list_with_isolation(ctx, tenant_id, workspaces, None).await
}

/// Like [`begin_workspace_list`], with an explicit isolation level for a read that aggregates several statements.
pub(crate) async fn begin_workspace_list_with_isolation(
    ctx: &loco_rs::app::AppContext,
    tenant_id: Uuid,
    workspaces: &[Uuid],
    isolation: Option<sea_orm::IsolationLevel>,
) -> Result<DatabaseTransaction, crate::YorishiroError> {
    use crate::error::ResultExt;

    if is_sqlite(&ctx.db) {
        return ctx.db.begin().await.internal();
    }
    let handle = DbHandle::of(ctx)?;
    let txn = handle
        .tenant
        .orm
        .begin_with_config(isolation, Some(sea_orm::AccessMode::ReadOnly))
        .await
        .internal()?;
    // UUID text never needs escaping in a PostgreSQL array literal.
    let workspace_list = workspaces
        .iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let scope = sea_orm::sea_query::Query::select()
        .expr(set_local("app.current_tenant", tenant_id.to_string()))
        .expr(set_local("app.current_workspace", Uuid::nil().to_string()))
        .expr(set_local(
            "app.workspace_list",
            format!("{{{workspace_list}}}"),
        ))
        .to_owned();
    txn.execute_raw(sea_orm::DatabaseBackend::Postgres.build(&scope))
        .await
        .internal()?;
    Ok(txn)
}

/// Begins a read-modify-write transaction, acquiring SQLite's writer reservation before reads.
/// Other backends retain their normal transaction semantics.
pub(crate) async fn begin_write(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    db.begin_with_options(sea_orm::TransactionOptions {
        sqlite_transaction_mode: Some(sea_orm::SqliteTransactionMode::Immediate),
        ..Default::default()
    })
    .await
}

/// Begins a read-only snapshot for deployment-wide checks that must see one consistent state.
///
/// SQLite has no isolation levels to set and serializes writers anyway; PostgreSQL takes a repeatable-read, read-only transaction so concurrent writers cannot split the reads.
pub(crate) async fn begin_read_snapshot(
    db: &DatabaseConnection,
) -> Result<DatabaseTransaction, crate::YorishiroError> {
    use crate::error::ResultExt;

    if is_sqlite(db) {
        return db.begin().await.internal();
    }
    db.begin_with_config(
        Some(sea_orm::IsolationLevel::RepeatableRead),
        Some(sea_orm::AccessMode::ReadOnly),
    )
    .await
    .internal()
}

pub(crate) async fn begin_workspace_write(
    ctx: &loco_rs::app::AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
) -> Result<DatabaseTransaction, crate::YorishiroError> {
    use crate::error::ResultExt;

    if is_sqlite(&ctx.db) {
        begin_write(&ctx.db).await.internal()
    } else {
        begin_workspace(ctx, tenant_id, workspace_id).await
    }
}

/// The control-plane connection: the identity pool on PostgreSQL, the application connection on SQLite.
pub(crate) fn identity_connection(
    ctx: &loco_rs::app::AppContext,
) -> Result<DatabaseConnection, crate::YorishiroError> {
    if is_sqlite(&ctx.db) {
        return Ok(ctx.db.clone());
    }
    Ok(DbHandle::of(ctx)?.identity_connection())
}

/// `identity` connects with the migration role, bypassing RLS for the control-plane tables (`user_users`/`tenant_memberships`) that have no tenant/workspace context yet to scope by.
#[derive(Clone)]
pub struct DbHandle {
    pub tenant: TenantDb,
    pub identity: PgPool,
}

impl DbHandle {
    pub(crate) fn of(ctx: &loco_rs::app::AppContext) -> Result<Self, crate::YorishiroError> {
        ctx.shared_store
            .get::<Self>()
            .or_internal("DbHandle missing")
    }

    pub(crate) fn identity_connection(&self) -> DatabaseConnection {
        sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(self.identity.clone())
    }
}

/// Generates an ID with no ordering contract.
#[must_use]
pub(crate) fn new_id() -> Uuid {
    Uuid::new_v4()
}

/// Generates a time-ordered ID for append-only records that sort by ID.
#[must_use]
pub(crate) fn ordered_id() -> Uuid {
    Uuid::now_v7()
}

#[must_use]
pub fn stamped_created_at(
    insert: bool,
    current: sea_orm::ActiveValue<chrono::DateTime<chrono::FixedOffset>>,
) -> sea_orm::ActiveValue<chrono::DateTime<chrono::FixedOffset>> {
    if insert && !current.is_set() {
        sea_orm::ActiveValue::Set(crate::data::time::now().into())
    } else {
        current
    }
}

/// A deliberate caller (a backfill, an import preserving original timestamps) is never overwritten.
///
/// It checks `is_set()` rather than `is_unchanged()`: a model built with `..Default::default()` leaves untouched fields `NotSet`.
#[must_use]
pub fn stamped_updated_at(
    current: sea_orm::ActiveValue<chrono::DateTime<chrono::FixedOffset>>,
) -> sea_orm::ActiveValue<chrono::DateTime<chrono::FixedOffset>> {
    if current.is_set() {
        current
    } else {
        sea_orm::ActiveValue::Set(crate::data::time::now().into())
    }
}

#[must_use]
pub fn stamped_updated_at_optional(
    current: sea_orm::ActiveValue<Option<chrono::DateTime<chrono::FixedOffset>>>,
) -> sea_orm::ActiveValue<Option<chrono::DateTime<chrono::FixedOffset>>> {
    if current.is_set() {
        current
    } else {
        sea_orm::ActiveValue::Set(Some(crate::data::time::now().into()))
    }
}

/// An `Authorized<R>` request holds one connection on its transaction and needs a second for the `last_used_at` update, which cannot share the transaction because a read-only handler drops it uncommitted.
///
/// With one connection the second acquire waits until the request ends and times out, so a handler needing a second connection fails with `500` after `connect_timeout`.
/// Rejecting boot turns that intermittent failure into a legible startup error.
pub fn require_min_sqlite_connections(max_connections: u32) -> Result<(), String> {
    if max_connections < 2 {
        return Err(format!(
            "database.max_connections is {max_connections}, but the SQLite backend requires at least 2: \
             an authenticated request holds one connection on its transaction while updating last_used_at \
             on a second. With only one, that second acquire waits out connect_timeout and fails, \
             surfacing as an intermittent 500 under load."
        ));
    }
    Ok(())
}

/// The lock is transaction-scoped, so it releases on commit or rollback without an unlock call to forget.
///
/// Takes anything implementing `ConnectionTrait` (a `DatabaseTransaction`, in practice), since every caller already holds one via `Authorized::txn()`.
///
/// A no-op on SQLite, which has no named-lock primitive to substitute: it excludes nothing there, so a caller that needs mutual exclusion on SQLite must get it from a conditional write of its own.
///
/// That is sound because every caller locks, reads a count or existence check, then writes in the same transaction.
/// SQLite allows one write transaction at a time, so a transaction committing after another has written gets `SQLITE_BUSY` and fails whole, which surfaces as a retryable error rather than an inconsistent write.
pub async fn lock_for_update(conn: &impl ConnectionTrait, key: &str) -> Result<(), DbErr> {
    lock_transaction(conn, key, false).await
}

/// Like [`lock_for_update`], but holders of the same key run side by side and exclude only an exclusive holder.
pub async fn lock_for_share(conn: &impl ConnectionTrait, key: &str) -> Result<(), DbErr> {
    lock_transaction(conn, key, true).await
}

async fn lock_transaction(
    conn: &impl ConnectionTrait,
    key: &str,
    shared: bool,
) -> Result<(), DbErr> {
    if conn.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
        return Ok(());
    }
    let function = if shared {
        "pg_advisory_xact_lock_shared"
    } else {
        "pg_advisory_xact_lock"
    };
    let lock = select_calls([call(function, [lock_key(key)])]);
    conn.execute_raw(sea_orm::DatabaseBackend::Postgres.build(&lock))
        .await?;
    Ok(())
}

fn tenant_membership_lock_key(tenant_id: Uuid) -> String {
    format!("tenant-membership:{tenant_id}")
}

/// Serializes everything that changes who belongs to a tenant, what its keys and policies grant, and how a key becomes a session.
///
/// Every writer takes this one lock first, so keep the key in this function: a copy with a typo would silently stop excluding the others.
pub async fn lock_tenant_membership(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<(), DbErr> {
    lock_for_update(conn, &tenant_membership_lock_key(tenant_id)).await
}

/// Held by every request that evaluates IAM.
///
/// Evaluations run side by side, while a change to membership, keys or policies waits for them and then excludes them.
/// A no-op on SQLite, whose single writer already excludes them.
pub async fn lock_tenant_membership_shared(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<(), DbErr> {
    lock_transaction(conn, &tenant_membership_lock_key(tenant_id), true).await
}

/// The lock lasts until `conn`'s transaction ends.
/// Always `true` on SQLite, which has no named-lock primitive and one writer process, so there is no other holder to exclude.
pub async fn try_lock_for_update(conn: &impl ConnectionTrait, key: &str) -> Result<bool, DbErr> {
    if conn.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
        return Ok(true);
    }
    let attempt = select_calls([])
        .expr_as(call("pg_try_advisory_xact_lock", [lock_key(key)]), "locked")
        .to_owned();
    let row = conn
        .query_one_raw(sea_orm::DatabaseBackend::Postgres.build(&attempt))
        .await?
        .ok_or_else(|| DbErr::Custom("advisory lock query returned no row".into()))?;
    row.try_get("", "locked")
}
