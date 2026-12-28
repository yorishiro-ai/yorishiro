//! The authenticated workspace transaction shared by REST handlers, MCP tools and model operations.

use sea_orm::{DatabaseConnection, DatabaseTransaction, IsolationLevel};

use crate::error::ResultExt;
use crate::error::YorishiroError;
use crate::models::access_keys::AuthContext;
use crate::models::iam::access::{
    WorkspaceTarget, authorize_workspace_action, hide_inferred_resource, permits_iam_action,
};
use crate::models::iam::policy::{Action, Resource};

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
    read_action: Option<Action>,
}

#[derive(Clone, Copy)]
enum SessionMode {
    Read,
    SnapshotRead,
    Write,
}

impl WorkspaceSession {
    async fn begin_in_mode(
        app: &loco_rs::app::AppContext,
        ctx: AuthContext,
        mode: SessionMode,
    ) -> Result<Self, YorishiroError> {
        let workspace_id = ctx.require_workspace()?;
        let txn = match mode {
            SessionMode::Write => {
                crate::db::begin_workspace_write(app, ctx.tenant_id, workspace_id).await?
            }
            SessionMode::Read => {
                crate::db::begin_workspace(app, ctx.tenant_id, workspace_id).await?
            }
            SessionMode::SnapshotRead => {
                crate::db::begin_workspace_with_isolation(
                    app,
                    ctx.tenant_id,
                    workspace_id,
                    Some(IsolationLevel::RepeatableRead),
                )
                .await?
            }
        };
        Ok(Self {
            ctx,
            txn,
            identity: app.db.clone(),
            authorization: None,
            inferred_resource: false,
            read_action: None,
        })
    }

    /// Resolves the target workspace and opens a write or read transaction.
    async fn open(
        app: &loco_rs::app::AppContext,
        mut actor: AuthContext,
        mode: SessionMode,
        target: WorkspaceTarget,
    ) -> Result<Self, YorishiroError> {
        let inferred_resource = target.inferred_resource(&actor);
        let read_action = target.read_action();
        actor.workspace_id = Some(
            target
                .resolve(&app.db, &actor)
                .await
                .map_err(|error| hide_inferred_resource(inferred_resource, error))?,
        );
        let mut session = Self::begin_in_mode(app, actor, mode).await?;
        session.inferred_resource = inferred_resource;
        session.read_action = read_action;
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
        let mut session = Self::open(app, actor, SessionMode::Write, target).await?;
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
        Self::read_in_mode(app, actor, target, action, SessionMode::Read, op).await
    }

    pub(crate) async fn snapshot_read<T>(
        app: &loco_rs::app::AppContext,
        actor: AuthContext,
        target: WorkspaceTarget,
        action: Action,
        op: impl AsyncFnOnce(&Self) -> Result<T, YorishiroError>,
    ) -> Result<T, YorishiroError> {
        Self::read_in_mode(app, actor, target, action, SessionMode::SnapshotRead, op).await
    }

    async fn read_in_mode<T>(
        app: &loco_rs::app::AppContext,
        actor: AuthContext,
        target: WorkspaceTarget,
        action: Action,
        mode: SessionMode,
        op: impl AsyncFnOnce(&Self) -> Result<T, YorishiroError>,
    ) -> Result<T, YorishiroError> {
        let mut session = Self::open(app, actor, mode, target).await?;
        session.require_action(action).await?;
        op(&session).await
    }

    pub fn workspace_id(&self) -> Result<uuid::Uuid, YorishiroError> {
        self.ctx.require_workspace()
    }

    #[must_use]
    pub const fn txn(&self) -> &DatabaseTransaction {
        &self.txn
    }

    pub(crate) async fn permits(&self, action: Action) -> Result<bool, YorishiroError> {
        permits_iam_action(
            self.authorization.as_ref().unwrap_or(&self.txn),
            &self.ctx,
            action,
            Resource::Workspace {
                tenant_id: self.ctx.tenant_id,
                workspace_id: self.workspace_id()?,
            },
        )
        .await
    }

    /// Checks the IAM action inside the session; the authorization transaction commits with it.
    pub async fn require_action(&mut self, action: Action) -> Result<(), YorishiroError> {
        match authorize_workspace_action(&self.txn, &self.identity, &self.ctx, action).await {
            Ok(authorization) => {
                self.authorization = authorization;
                Ok(())
            }
            Err(error @ YorishiroError::AccessDenied { .. }) if self.may_read().await? => {
                Err(error)
            }
            Err(error) => Err(hide_inferred_resource(self.inferred_resource, error)),
        }
    }

    /// Whether the caller may read what an inferred target names.
    async fn may_read(&self) -> Result<bool, YorishiroError> {
        let Some(action) = self.read_action.filter(|_| self.inferred_resource) else {
            return Ok(false);
        };
        let authorization = crate::db::begin_authorization(&self.identity)
            .await
            .internal()?;
        permits_iam_action(
            authorization.as_ref().unwrap_or(&self.txn),
            &self.ctx,
            action,
            Resource::Workspace {
                tenant_id: self.ctx.tenant_id,
                workspace_id: self.ctx.require_workspace()?,
            },
        )
        .await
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
