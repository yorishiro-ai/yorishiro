//! The authenticated workspace transaction shared by REST handlers, MCP tools and model operations.

use sea_orm::{DatabaseConnection, DatabaseTransaction};

use crate::error::ResultExt;
use crate::error::YorishiroError;
use crate::models::access_keys::AuthContext;
use crate::models::iam::access::{
    WorkspaceTarget, authorize_workspace_action, hide_inferred_resource,
};
use crate::models::iam::policy::Action;

/// An authenticated caller bound to one workspace, with a transaction whose RLS context is already set.
///
/// There is no way to obtain a `DatabaseTransaction` on the tenant pool except through this type, which structurally prevents forgetting the authorization check.
///
/// **A write handler must call `.commit().await?` before returning, or every write it made is silently discarded** (`DatabaseTransaction` rolls back on drop).
/// A read-only handler can just let it drop; a rollback of nothing-written is a no-op.
pub struct WorkspaceSession {
    pub ctx: AuthContext,
    txn: DatabaseTransaction,
    identity: DatabaseConnection,
    authorization: Option<DatabaseTransaction>,
    inferred_resource: bool,
}

impl WorkspaceSession {
    /// Opens the workspace transaction an authenticated caller already named.
    pub async fn begin(
        app: &loco_rs::app::AppContext,
        ctx: AuthContext,
        write: bool,
    ) -> Result<Self, YorishiroError> {
        let workspace_id = ctx.require_workspace()?;
        // Touch independently: read handlers roll their workspace transaction back on drop.
        crate::models::access_keys::Entity::touch_authenticated(app, &ctx).await?;
        Self::begin_scoped(app, ctx, workspace_id, write).await
    }

    async fn begin_scoped(
        app: &loco_rs::app::AppContext,
        ctx: AuthContext,
        workspace_id: uuid::Uuid,
        write: bool,
    ) -> Result<Self, YorishiroError> {
        let txn = if write {
            crate::db::begin_workspace_write(app, ctx.tenant_id, workspace_id).await?
        } else {
            crate::db::begin_workspace(app, ctx.tenant_id, workspace_id).await?
        };
        Ok(Self {
            ctx,
            txn,
            identity: app.db.clone(),
            authorization: None,
            inferred_resource: false,
        })
    }

    /// Resolves the target workspace and opens a write or read transaction.
    pub(crate) async fn open(
        app: &loco_rs::app::AppContext,
        mut actor: AuthContext,
        write: bool,
        target: WorkspaceTarget,
    ) -> Result<Self, YorishiroError> {
        let inferred_resource = target.inferred_resource(&actor);
        actor.workspace_id = Some(
            target
                .resolve(&app.db, &actor)
                .await
                .map_err(|error| hide_inferred_resource(inferred_resource, error))?,
        );
        let mut session = Self::begin(app, actor, write).await?;
        session.inferred_resource = inferred_resource;
        Ok(session)
    }

    /// Opens a session for `target`, optionally checks `action`, runs a writing `op` and commits.
    ///
    /// This is the whole lifecycle of an ordinary write, so REST handlers and MCP tools call one model function each.
    pub(crate) async fn run<T>(
        app: &loco_rs::app::AppContext,
        actor: AuthContext,
        target: WorkspaceTarget,
        action: Option<Action>,
        op: impl AsyncFnOnce(&Self) -> Result<T, YorishiroError>,
    ) -> Result<T, YorishiroError> {
        let mut session = Self::open(app, actor, true, target).await?;
        if let Some(action) = action {
            session.require_action(action).await?;
        }
        let output = op(&session).await?;
        session.commit().await?;
        Ok(output)
    }

    /// Like [`Self::run`] for a read: nothing is committed, so the transaction rolls back on drop.
    pub(crate) async fn read<T>(
        app: &loco_rs::app::AppContext,
        actor: AuthContext,
        target: WorkspaceTarget,
        action: Action,
        op: impl AsyncFnOnce(&Self) -> Result<T, YorishiroError>,
    ) -> Result<T, YorishiroError> {
        let mut session = Self::open(app, actor, false, target).await?;
        session.require_action(action).await?;
        op(&session).await
    }

    /// Authorizes an already selected workspace and holds the membership lock through commit.
    pub(crate) async fn write_selected<T>(
        app: &loco_rs::app::AppContext,
        actor: AuthContext,
        action: Action,
        op: impl AsyncFnOnce(&DatabaseTransaction) -> Result<T, YorishiroError>,
    ) -> Result<T, YorishiroError> {
        let workspace_id = actor.require_workspace()?;
        let mut session = Self::begin_scoped(app, actor, workspace_id, true).await?;
        session.require_action(action).await?;
        let value = op(session.txn()).await?;
        session.commit().await?;
        Ok(value)
    }

    pub fn workspace_id(&self) -> Result<uuid::Uuid, YorishiroError> {
        self.ctx.require_workspace()
    }

    #[must_use]
    pub const fn txn(&self) -> &DatabaseTransaction {
        &self.txn
    }

    /// Checks the IAM action inside the session; the authorization transaction commits with it.
    pub async fn require_action(&mut self, action: Action) -> Result<(), YorishiroError> {
        self.authorization =
            authorize_workspace_action(&self.txn, &self.identity, &self.ctx, action)
                .await
                .map_err(|error| hide_inferred_resource(self.inferred_resource, error))?;
        Ok(())
    }

    /// Commits the workspace transaction and then the authorization one.
    pub async fn commit(self) -> Result<(), YorishiroError> {
        self.txn.commit().await.internal()?;
        if let Some(authorization) = self.authorization {
            authorization.commit().await.internal()?;
        }
        Ok(())
    }
}
