use loco_rs::prelude::*;
use loco_rs::task::Vars;
use sea_orm::DatabaseConnection;

pub struct ReadAuditEvents;

#[async_trait]
impl Task for ReadAuditEvents {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "read_audit_events".into(),
            detail: "Print API trail rows as JSON lines: tenant_id:<uuid|none> [limit:<n>]; reads rows of retired tenants and rows no tenant owns".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, vars: &Vars) -> Result<()> {
        let limit = vars
            .cli
            .get("limit")
            .map_or(Ok(100), |raw| raw.parse::<u64>())
            .map_err(|_| Error::Message("limit is not a number".into()))?;
        let max = crate::models::pagination::MAX_LIST_LIMIT.cast_unsigned();
        if limit > max {
            return Err(Error::Message(format!("limit is at most {max}")));
        }
        for row in rows(&ctx.db, vars.cli_arg("tenant_id")?, limit).await? {
            println!(
                "{}",
                serde_json::to_string(&crate::dtos::iam::ApiEventRecord::from(row))?
            );
        }
        Ok(())
    }
}

/// The newest trail rows of one tenant, or of no tenant when `scope` is `none`.
pub async fn rows(
    db: &DatabaseConnection,
    scope: &str,
    limit: u64,
) -> Result<Vec<crate::models::api_events::Model>> {
    let tenant_id = if scope == "none" {
        None
    } else {
        Some(
            scope
                .parse::<Uuid>()
                .map_err(|_| Error::Message("tenant_id is a UUID or none".into()))?,
        )
    };
    crate::models::api_events::Model::list_for_operator(db, tenant_id, limit)
        .await
        .map_err(Error::wrap)
}
