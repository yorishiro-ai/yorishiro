//! Resolving a presented key to its workspace and tenant, and recording its use.

use super::{
    AuthContext, ColumnTrait, ConnectionTrait, DbHandle, Entity, EntityTrait, Expr,
    FromQueryResult, Model, PresentedCredential, QueryFilter, ResultExt, Uuid, YorishiroError,
};

impl Entity {
    pub(crate) async fn authenticate_for_app(
        app: &loco_rs::app::AppContext,
        presented_key: &PresentedCredential<'_>,
        requested_workspace: Option<Uuid>,
    ) -> Result<AuthContext, YorishiroError> {
        if crate::db::is_sqlite(&app.db) {
            Self::authenticate_sqlite(&app.db, presented_key, requested_workspace).await
        } else {
            let db = DbHandle::of(app)?;
            Self::authenticate(&db, presented_key, requested_workspace).await
        }
    }

    /// Verifies a presented raw access key and resolves the tenant it belongs to and the workspace it acts on.
    ///
    /// The tenant is not known yet, so the RLS session variables cannot be set, which is why this takes the whole [`DbHandle`] rather than a scoped connection.
    /// The `authenticate_access_key` SECURITY DEFINER function reads through RLS and returns only `id`, `tenant_id` and `user_id`, never `key_hash`.
    ///
    /// The workspace is `requested_workspace` when present, otherwise the tenant's only workspace, otherwise none.
    pub async fn authenticate(
        db: &DbHandle,
        presented_key: &PresentedCredential<'_>,
        requested_workspace: Option<Uuid>,
    ) -> Result<AuthContext, YorishiroError> {
        use sea_orm::sea_query::{Alias, Expr, Func, Query};
        #[derive(sea_orm::FromQueryResult)]
        struct Credential {
            id: Uuid,
            tenant_id: Uuid,
            user_id: Option<Uuid>,
        }
        let (hash, kind) = presented_key.hash_and_kind();
        let query = Query::select()
            .columns(["id", "tenant_id", "user_id"].map(Alias::new))
            .from_function(
                Func::cust(Alias::new("authenticate_access_key"))
                    .arg(Expr::val(hash))
                    .arg(Expr::val(kind.as_db_str()))
                    .arg(Expr::val(presented_key.session_token_hash())),
                Alias::new("credential"),
            )
            .to_owned();
        let conn =
            sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(db.tenant.pool().clone());
        let row = Credential::find_by_statement(conn.get_database_backend().build(&query))
            .one(&conn)
            .await
            .internal()?;

        let row = row.ok_or(YorishiroError::Unauthenticated)?;
        let workspace_id = Self::resolve_key_workspace(
            &db.identity_connection(),
            row.tenant_id,
            requested_workspace,
        )
        .await?;
        AuthContext {
            access_key_id: row.id,
            workspace_id,
            tenant_id: row.tenant_id,
            user_id: row.user_id,
        }
        .with_current_membership(&db.identity_connection())
        .await
    }

    /// The requested workspace, when it belongs to the credential's tenant.
    async fn resolve_key_workspace(
        conn: &impl ConnectionTrait,
        tenant_id: Uuid,
        requested: Option<Uuid>,
    ) -> Result<Option<Uuid>, YorishiroError> {
        if let Some(requested) = requested {
            crate::models::iam::access::require_tenant_workspace(conn, tenant_id, requested)
                .await?;
            return Ok(Some(requested));
        }
        Ok(None)
    }

    /// SQLite equivalent of [`Self::authenticate`], for a deployment with no `DbHandle`.
    ///
    /// SQLite has no RLS, so this queries the tables directly instead of calling the SECURITY DEFINER function.
    pub async fn authenticate_sqlite(
        conn: &impl ConnectionTrait,
        presented_key: &PresentedCredential<'_>,
        requested_workspace: Option<Uuid>,
    ) -> Result<AuthContext, YorishiroError> {
        let key = Self::find_sqlite_auth_context(conn, presented_key)
            .await?
            .ok_or(YorishiroError::Unauthenticated)?;
        let workspace_id =
            Self::resolve_key_workspace(conn, key.tenant_id, requested_workspace).await?;
        AuthContext {
            access_key_id: key.id,
            workspace_id,
            tenant_id: key.tenant_id,
            user_id: key.user_id,
        }
        .with_current_membership(conn)
        .await
    }

    /// Verifies an `AWS4-HMAC-SHA256` request and resolves the key that signed it.
    ///
    /// The `AccessKeyId` in the signature scope is the key's public prefix. PostgreSQL
    /// resolves it through the SECURITY DEFINER `access_key_by_prefix` function, which
    /// returns the stored secret ciphertext for an active key; SQLite queries the table
    /// directly. The signature is checked against the decrypted secret.
    pub(crate) async fn authenticate_signed(
        app: &loco_rs::app::AppContext,
        header: &str,
        method: &axum::http::Method,
        uri: &axum::http::Uri,
        headers: &[(String, String)],
        requested_workspace: Option<Uuid>,
    ) -> Result<AuthContext, YorishiroError> {
        use sea_orm::sea_query::{Alias, Expr, Func, Query};
        #[derive(FromQueryResult)]
        struct SignedKey {
            id: Uuid,
            tenant_id: Uuid,
            user_id: Option<Uuid>,
            secret_ciphertext: Option<Vec<u8>>,
            session_token_hash: Option<Vec<u8>>,
        }
        let authorization = super::sigv4::parse(header)?;
        let presented_token = headers
            .iter()
            .find(|(name, _)| name == "x-amz-security-token")
            .map(|(_, value)| value.as_str());
        if presented_token.is_some() && !authorization.covers("x-amz-security-token") {
            return Err(YorishiroError::Unauthenticated);
        }
        if crate::db::is_sqlite(&app.db) {
            use crate::models::_entities::access_keys::Column;
            let key = Self::find()
                .filter(Column::KeyPrefix.eq(authorization.access_key_id))
                .one(&app.db)
                .await
                .internal()?
                .filter(Model::is_active)
                .ok_or(YorishiroError::Unauthenticated)?;
            if !Self::session_token_matches(key.session_token_hash.as_deref(), presented_token) {
                return Err(YorishiroError::Unauthenticated);
            }
            Self::verify_signed_key(&key, &authorization, method, uri, headers)?;
            let workspace_id =
                Self::resolve_key_workspace(&app.db, key.tenant_id, requested_workspace).await?;
            return AuthContext {
                access_key_id: key.id,
                workspace_id,
                tenant_id: key.tenant_id,
                user_id: key.user_id,
            }
            .with_current_membership(&app.db)
            .await;
        }

        let db = DbHandle::of(app)?;
        let query = Query::select()
            .columns(
                [
                    "id",
                    "tenant_id",
                    "user_id",
                    "secret_ciphertext",
                    "session_token_hash",
                ]
                .map(Alias::new),
            )
            .from_function(
                Func::cust(Alias::new("access_key_by_prefix"))
                    .arg(Expr::val(authorization.access_key_id)),
                Alias::new("credential"),
            )
            .to_owned();
        let conn =
            sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(db.tenant.pool().clone());
        let key = SignedKey::find_by_statement(conn.get_database_backend().build(&query))
            .one(&conn)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        if !Self::session_token_matches(key.session_token_hash.as_deref(), presented_token) {
            return Err(YorishiroError::Unauthenticated);
        }
        let ciphertext = key
            .secret_ciphertext
            .as_deref()
            .ok_or(YorishiroError::Unauthenticated)?;
        let secret = super::secret::decrypt(ciphertext)?;
        super::sigv4::verify(
            &authorization,
            &super::sigv4::SignedRequest {
                method: method.as_str(),
                uri,
                headers,
            },
            &secret,
            crate::data::time::now().to_utc(),
        )?;
        let workspace_id = Self::resolve_key_workspace(
            &db.identity_connection(),
            key.tenant_id,
            requested_workspace,
        )
        .await?;
        AuthContext {
            access_key_id: key.id,
            workspace_id,
            tenant_id: key.tenant_id,
            user_id: key.user_id,
        }
        .with_current_membership(&db.identity_connection())
        .await
    }

    /// A key with a session token requires the matching `x-amz-security-token`.
    fn session_token_matches(expected: Option<&[u8]>, presented: Option<&str>) -> bool {
        expected.is_none_or(|expected| {
            presented.is_some_and(|token| super::hash_key(token) == expected)
        })
    }

    /// Checks the signature of a key read on SQLite.
    fn verify_signed_key(
        key: &Model,
        authorization: &super::sigv4::Authorization<'_>,
        method: &axum::http::Method,
        uri: &axum::http::Uri,
        headers: &[(String, String)],
    ) -> Result<(), YorishiroError> {
        let ciphertext = key
            .secret_ciphertext
            .as_deref()
            .ok_or(YorishiroError::Unauthenticated)?;
        let secret = super::secret::decrypt(ciphertext)?;
        super::sigv4::verify(
            authorization,
            &super::sigv4::SignedRequest {
                method: method.as_str(),
                uri,
                headers,
            },
            &secret,
            crate::data::time::now().to_utc(),
        )
    }

    /// Records authenticated usage outside the request transaction, preserving read-only requests' timestamps.
    /// A key is stamped at most once a minute, so a busy key does not rewrite one row on every request.
    /// Connection failures are best-effort on both backends and never reject a valid credential.
    pub(crate) async fn touch_authenticated(
        app: &loco_rs::app::AppContext,
        auth: &AuthContext,
    ) -> Result<(), YorishiroError> {
        if crate::db::is_sqlite(&app.db) {
            Self::touch_last_used(&app.db, auth.access_key_id).await;
            return Ok(());
        }
        let db = DbHandle::of(app)?;
        let connection = match auth.workspace_id {
            Some(workspace_id) => {
                db.tenant
                    .acquire_for_workspace(auth.tenant_id, workspace_id)
                    .await
            }
            None => db.tenant.acquire_for_tenant(auth.tenant_id).await,
        };
        match connection {
            Ok(mut conn) => {
                if let Err(error) =
                    Self::touch_last_used_on_connection(conn.as_mut(), auth.access_key_id).await
                {
                    tracing::warn!(caller = %auth.yrn(), %error, "failed to update access key last_used_at");
                }
            }
            Err(error) => {
                tracing::warn!(caller = %auth.yrn(), %error, "failed to acquire connection to touch last_used_at");
            }
        }
        Ok(())
    }

    /// Records the key's last-used timestamp on a raw `sqlx` connection.
    /// Best effort: a failure does not affect the authentication outcome.
    ///
    /// It does not run on the request's `DatabaseTransaction`, because a read-only handler drops that transaction without committing and the update would roll back with it.
    pub(crate) async fn touch_last_used_on_connection(
        conn: &mut sea_orm::sqlx::PgConnection,
        access_key_id: Uuid,
    ) -> Result<(), YorishiroError> {
        use crate::models::_entities::access_keys::Column;
        use sea_orm::sea_query::{Expr, ExprTrait, Func, PostgresQueryBuilder, Query};
        // Raw execution: the update must run on this RLS-scoped pooled connection, which SeaORM cannot take; the statement itself is built with SeaQuery.
        let (sql, _) =
            Query::update()
                .table(Self)
                .value(
                    Column::LastUsedAt,
                    Func::cust(sea_orm::sea_query::Alias::new("now")),
                )
                .and_where(Expr::col(Column::Id).eq(access_key_id))
                .and_where(Expr::col(Column::LastUsedAt).is_null().or(
                    Expr::col(Column::LastUsedAt).lt(Expr::cust("now() - interval '1 minute'")),
                ))
                .build(PostgresQueryBuilder);
        sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql))
            .bind(access_key_id)
            .execute(conn)
            .await
            .internal()?;
        Ok(())
    }

    pub(crate) async fn find_sqlite_auth_context(
        conn: &impl ConnectionTrait,
        presented_key: &PresentedCredential<'_>,
    ) -> Result<Option<Model>, YorishiroError> {
        use crate::models::_entities::access_keys::Column;

        let (key_hash, kind) = presented_key.hash_and_kind();
        let Some(key) = Self::find()
            .filter(Column::KeyHash.eq(key_hash))
            .filter(Column::Kind.eq(kind.as_db_str()))
            .one(conn)
            .await
            .internal()?
        else {
            return Ok(None);
        };
        if !key.is_active() {
            return Ok(None);
        }
        if let Some(expected) = key.session_token_hash.as_deref()
            && presented_key.session_token_hash().as_deref() != Some(expected)
        {
            return Ok(None);
        }
        Ok(Some(key))
    }

    pub(crate) async fn touch_last_used(conn: &impl ConnectionTrait, access_key_id: Uuid) {
        use crate::models::_entities::access_keys::Column;

        let now = crate::data::time::now();
        if let Err(err) = Self::update_many()
            .col_expr(Column::LastUsedAt, Expr::value(now))
            .filter(Column::Id.eq(access_key_id))
            .filter(
                sea_orm::Condition::any()
                    .add(Column::LastUsedAt.is_null())
                    .add(Column::LastUsedAt.lt(now - chrono::Duration::minutes(1))),
            )
            .exec(conn)
            .await
        {
            tracing::warn!(error = %err, "failed to update access key last_used_at");
        }
    }
}
