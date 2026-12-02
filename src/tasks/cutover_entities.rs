use std::path::Path;

use loco_rs::prelude::*;

use crate::error::{ResultExt, YorishiroError};
use crate::models::transfer::verification::EntityManifest;

pub(crate) struct CutoverEntities;

#[async_trait]
impl Task for CutoverEntities {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "cutover_entities".into(),
            detail: "Snapshot or verify entity hashes on a quiescent database: mode:<snapshot|verify> manifest:<path>".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        let path = Path::new(vars.cli_arg("manifest")?);
        let mode = vars.cli_arg("mode")?;
        if !matches!(mode, "snapshot" | "verify") {
            return Err(YorishiroError::ValidationFailed {
                message: "unknown entity verification mode".into(),
                details: vec![],
                hint: "use mode:snapshot or mode:verify".into(),
            }
            .into());
        }
        let current = EntityManifest::read(&ctx.db).await?;
        if mode == "snapshot" {
            let count = current.len();
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || write_snapshot(&path, &current))
                .await
                .internal()??;
            println!("captured {count} entity hashes");
        } else {
            let expected =
                serde_json::from_slice::<EntityManifest>(&tokio::fs::read(path).await.internal()?)?;
            let differences = expected.compare(&current)?;
            println!("{}", serde_json::to_string_pretty(&differences)?);
            if !differences.is_empty() {
                return Err(YorishiroError::Conflict {
                    message: "entity verification failed; keep the source deployment recoverable"
                        .into(),
                }
                .into());
            }
        }
        Ok(())
    }
}

fn write_snapshot(path: &Path, manifest: &EntityManifest) -> Result<(), YorishiroError> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory).internal()?;
    serde_json::to_writer(file.as_file_mut(), manifest).internal()?;
    file.as_file().sync_all().internal()?;
    file.persist_noclobber(path).internal()?;
    Ok(())
}
