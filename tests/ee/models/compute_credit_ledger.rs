use loco_rs::app::AppContext;
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::edition::ee::models::compute_credit_ledger::{
    Reservation, balance, earn, open_reservations, reserve, settle,
};
use yorishiro::models::pagination::ListParams;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn credit_reservations_serialize_spending_and_settle_only_once() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let workspace = tenant.workspace_id;
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        earn(&ctx.db, workspace, 10).await.unwrap();

        let (left, right) = tokio::join!(
            reserve(&ctx.db, workspace, first, 7),
            reserve(&ctx.db, workspace, second, 7),
        );
        let (winner, other) = match (left.unwrap(), right.unwrap()) {
            (Reservation::Created, Reservation::Insufficient) => (first, second),
            (Reservation::Insufficient, Reservation::Created) => (second, first),
            tuple => panic!("expected one reservation and one rejection, got {tuple:?}"),
        };
        assert_eq!(balance(&ctx.db, workspace).await.unwrap(), 3);
        let open = open_reservations(&ctx.db, workspace, ListParams::default())
            .await
            .unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].reservation_id, winner);
        assert_eq!(open[0].reserved_credits, 7);
        assert_eq!(
            inspect_reservations(&ctx, workspace).await,
            serde_json::json!([{"reservation_id": winner, "reserved_credits": 7}])
        );
        assert_eq!(
            reserve(&ctx.db, workspace, winner, 7).await.unwrap(),
            Reservation::Existing
        );
        assert!(reserve(&ctx.db, workspace, winner, 6).await.is_err());
        assert!(settle(&ctx.db, workspace, other, 0).await.is_err());
        assert!(settle(&ctx.db, workspace, winner, 8).await.is_err());

        let (left, right) = tokio::join!(
            settle(&ctx.db, workspace, winner, 4),
            settle(&ctx.db, workspace, winner, 4),
        );
        left.unwrap();
        right.unwrap();
        assert!(settle(&ctx.db, workspace, winner, 0).await.is_err());
        assert_eq!(balance(&ctx.db, workspace).await.unwrap(), 6);
        assert_eq!(
            reserve(&ctx.db, workspace, winner, 7).await.unwrap(),
            Reservation::Settled
        );

        assert_eq!(
            reserve(&ctx.db, workspace, other, 6).await.unwrap(),
            Reservation::Created
        );
        settle(&ctx.db, workspace, other, 6).await.unwrap();
        assert!(settle(&ctx.db, workspace, other, 0).await.is_err());
        assert_eq!(balance(&ctx.db, workspace).await.unwrap(), 0);

        earn(&ctx.db, workspace, 2).await.unwrap();
        let cancelled = Uuid::now_v7();
        assert_eq!(
            reserve(&ctx.db, workspace, cancelled, 2).await.unwrap(),
            Reservation::Created
        );
        settle(&ctx.db, workspace, cancelled, 0).await.unwrap();
        settle(&ctx.db, workspace, cancelled, 0).await.unwrap();
        assert_eq!(balance(&ctx.db, workspace).await.unwrap(), 2);
        assert!(
            open_reservations(&ctx.db, workspace, ListParams::default())
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

async fn inspect_reservations(ctx: &AppContext, workspace: Uuid) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let mut config = ctx.config.clone();
    config.logger.enable = false;
    config.database.auto_migrate = false;
    config.database.dangerously_truncate = false;
    config.database.dangerously_recreate = false;
    std::fs::write(
        directory.path().join("development.yaml"),
        serde_yaml::to_string(&config).unwrap(),
    )
    .unwrap();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_yorishiro"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("LOCO_ENV", "development")
            .env("LOCO_CONFIG_FOLDER", directory.path())
            .args([
                "task",
                "inspect_credit_reservations",
                &format!("workspace_id:{workspace}"),
            ])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "inspect_credit_reservations failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
