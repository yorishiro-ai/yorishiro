//! The `limit`/`offset` pair every `list` function takes, and the clamp it's checked against.

/// Applies to every paginated list.
/// Search ranks by relevance rather than paging over a stable order, so it keeps its own smaller default.
pub(crate) const DEFAULT_LIST_LIMIT: i64 = 25;

pub const MAX_LIST_LIMIT: i64 = 200;

/// `limit`/`offset`, clamped to `[1, MAX_LIST_LIMIT]` and `[0, ∞)` respectively.
/// A table's own `ListXQuery` embeds this alongside its own filters.
#[derive(Clone, Copy)]
pub struct ListParams {
    pub limit: i64,
    pub offset: i64,
}

impl Default for ListParams {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIST_LIMIT,
            offset: 0,
        }
    }
}

impl ListParams {
    #[must_use]
    pub fn new(limit: Option<i64>, offset: Option<i64>) -> Self {
        Self {
            limit: limit.unwrap_or(DEFAULT_LIST_LIMIT),
            offset: offset.unwrap_or(0),
        }
    }

    #[must_use]
    pub fn limit(&self) -> u64 {
        self.limit.clamp(1, MAX_LIST_LIMIT).cast_unsigned()
    }

    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset.max(0).cast_unsigned()
    }
}
