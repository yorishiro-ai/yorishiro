use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::edition::ee::models::inference_jobs::{self, InferenceJobStatus};

#[test]
fn status_spellings_match_the_persisted_contract() {
    for (status, wire) in [
        (InferenceJobStatus::Queued, "queued"),
        (InferenceJobStatus::Running, "running"),
        (InferenceJobStatus::Completed, "completed"),
        (InferenceJobStatus::Failed, "failed"),
    ] {
        assert_eq!(status.as_db_str(), wire);
    }
}

#[tokio::test]
async fn lifecycle_transitions_from_queued_to_completed_or_failed() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let fixture = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = ctx.db.clone();

        for terminal in [InferenceJobStatus::Completed, InferenceJobStatus::Failed] {
            let job_id = Uuid::new_v4();
            inference_jobs::create(&db, job_id, fixture.workspace_id, "notes")
                .await
                .expect("create job");
            assert_eq!(
                inference_jobs::get(&db, job_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                InferenceJobStatus::Queued
            );
            match terminal {
                InferenceJobStatus::Completed => {
                    assert!(inference_jobs::claim(&db, job_id).await.unwrap());
                    assert_eq!(
                        inference_jobs::get(&db, job_id)
                            .await
                            .unwrap()
                            .unwrap()
                            .status,
                        InferenceJobStatus::Running
                    );
                    crate::ee::inference_fixtures::complete(&db, job_id, 3, 1)
                        .await
                        .unwrap();
                }
                InferenceJobStatus::Failed => {
                    assert!(inference_jobs::claim(&db, job_id).await.unwrap());
                    assert_eq!(
                        inference_jobs::get(&db, job_id)
                            .await
                            .unwrap()
                            .unwrap()
                            .status,
                        InferenceJobStatus::Running
                    );
                    crate::ee::inference_fixtures::fail(&db, job_id, "provider failed")
                        .await
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let record = inference_jobs::get(&db, job_id).await.unwrap().unwrap();
            assert_eq!(record.status, terminal);
        }
    })
    .await;
}
