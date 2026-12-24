//! The order a listing uses and the opaque cursor that resumes it.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::YorishiroError;

/// The timestamp a listing sorts by, with `id` breaking ties.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum EntityOrderBy {
    #[default]
    CreatedAt,
    UpdatedAt,
}

/// The direction of a listing's order.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Asc,
    #[default]
    Desc,
}

/// Where the next page of a listing starts: just past one entity, in one order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityCursor {
    pub at: DateTime<Utc>,
    pub id: Uuid,
}

#[derive(Serialize, Deserialize)]
struct CursorBody {
    /// The timestamp column's value for the last entity returned.
    at: String,
    id: Uuid,
    by: EntityOrderBy,
    dir: SortDirection,
}

impl EntityCursor {
    /// Encodes the cursor together with the order it belongs to, so a cursor cannot be replayed under another order.
    #[must_use]
    pub fn encode(&self, by: EntityOrderBy, dir: SortDirection) -> String {
        let body = CursorBody {
            at: self.at.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            id: self.id,
            by,
            dir,
        };
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&body).unwrap_or_default())
    }

    /// # Errors
    /// Rejects text that is not a cursor, or one issued for a different order.
    pub fn decode(
        text: &str,
        by: EntityOrderBy,
        dir: SortDirection,
    ) -> Result<Self, YorishiroError> {
        let invalid = |problem: &str| {
            YorishiroError::ValidationFailed {
            message: format!("cursor is not valid: {problem}"),
            details: vec![],
            hint: "pass next_cursor from the previous page unchanged, with the same order_by and order".into(),
        }
        };
        let bytes = URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| invalid("it is not a cursor"))?;
        let body: CursorBody =
            serde_json::from_slice(&bytes).map_err(|_| invalid("it is not a cursor"))?;
        if body.by != by || body.dir != dir {
            return Err(invalid("it was issued for a different order"));
        }
        let at = DateTime::parse_from_rfc3339(&body.at)
            .map_err(|_| invalid("it is not a cursor"))?
            .with_timezone(&Utc);
        Ok(Self { at, id: body.id })
    }
}
