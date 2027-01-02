//! The workspace list resolves embedding metadata once, not once per workspace.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry;

use crate::requests::boot_request_with;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use yorishiro::App;

/// Counts `SQLx` statement events whose SQL reads `workspace_embedding_keys`.
#[derive(Clone, Default)]
struct EmbeddingKeyQueries(Arc<AtomicUsize>);

struct Statement(bool);

impl Visit for Statement {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "db.statement" && value.contains("workspace_embedding_keys") {
            self.0 = true;
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "db.statement"
            && format!("{value:?}").contains("workspace_embedding_keys")
        {
            self.0 = true;
        }
    }
}

impl<S: Subscriber> Layer<S> for EmbeddingKeyQueries {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut statement = Statement(false);
        event.record(&mut statement);
        if statement.0 {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// Runs on PostgreSQL only: SQLx executes statements on the caller's task there, so the thread-local subscriber sees exactly this request's queries.
#[tokio::test]
async fn listing_workspaces_resolves_embedding_metadata_once() {
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request_with::<App, _, _>(
        &[("database.enable_logging", true.into())],
        |request, ctx| async move {
            crate::requests::require_licence(&ctx);
            let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let key = crate::requests::fixtures::issue_tenant_key(
                &ctx,
                tenant.tenant_id,
                tenant.owner_id,
            )
            .await;
            let auth = format!("Bearer {key}");
            for name in ["second", "third"] {
                request
                    .post("/api/workspaces")
                    .add_header("Authorization", &auth)
                    .json(&serde_json::json!({"resource_tags": {"Name": name}}))
                    .await
                    .assert_status(StatusCode::CREATED);
            }

            let queries = EmbeddingKeyQueries::default();
            let subscriber = registry().with(queries.clone());
            let guard = tracing::subscriber::set_default(subscriber);
            request
                .get("/api/workspaces")
                .add_header("Authorization", &auth)
                .await
                .assert_status_ok();
            let count = queries.0.load(Ordering::Relaxed);
            drop(guard);

            assert_eq!(
                count, 1,
                "the workspace list must run one embedding-key query for three workspaces"
            );
        },
    )
    .await;
}

/// A failed lookup must not present the deployment's model as the workspace's own.
#[cfg(feature = "enterprise")]
#[tokio::test]
async fn listing_workspaces_reports_a_failed_embedding_lookup() {
    use sea_orm::ConnectionTrait;

    boot_request_with::<App, _, _>(&[], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        ctx.db
            .execute_unprepared("DROP TABLE workspace_embedding_keys")
            .await
            .unwrap();
        request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    })
    .await;
}
