//! Request types shared by every list endpoint.

use crate::error::YorishiroError;

/// Omitted fields stay unchanged; a present null clears the value.
#[derive(Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum NullableUpdate<T> {
    #[default]
    #[serde(skip)]
    Keep,
    Replace(Option<T>),
}

impl<T> NullableUpdate<T> {
    pub(crate) const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }
}

/// The `limit`/`offset` query-string pair every list endpoint accepts, the same pair the MCP list tools take.
/// `#[serde(flatten)]` this into a request's own `Params` struct alongside its filters.
#[derive(Default, serde::Deserialize, schemars::JsonSchema)]
#[schemars(inline)]
pub struct PageParams {
    #[serde(default, deserialize_with = "number_or_text")]
    #[schemars(with = "Option<i64>")]
    pub limit: Option<i64>,
    #[serde(default, deserialize_with = "number_or_text")]
    #[schemars(with = "Option<i64>")]
    pub offset: Option<i64>,
}

impl From<PageParams> for crate::models::pagination::ListParams {
    fn from(params: PageParams) -> Self {
        Self::new(params.limit, params.offset)
    }
}

/// A flattened query string reaches serde as text, so a number may arrive quoted.
pub(crate) fn number_or_text<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + std::str::FromStr,
    T::Err: std::fmt::Display,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Value<T> {
        Number(T),
        Text(String),
    }
    match <Option<Value<T>> as serde::Deserialize>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Value::Number(number)) => Ok(Some(number)),
        Some(Value::Text(text)) => text.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

/// Implements `From<&T> for ListParams` for request types with `limit` and `offset` fields.
macro_rules! list_params_from {
    ($($request:ty),+ $(,)?) => {$(
        impl From<&$request> for $crate::models::pagination::ListParams {
            fn from(request: &$request) -> Self {
                Self::new(request.limit, request.offset)
            }
        }
    )+};
}
pub(crate) use list_params_from;

/// Parses a query-string `filter` parameter (a JSON object, e.g. `{"status":"active"}`) used as a JSONB containment filter.
/// `None`/empty means no filter.
pub(crate) fn parse_filter_param(
    raw: Option<String>,
) -> Result<Option<serde_json::Value>, YorishiroError> {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw)
        .map(|filter| Some(filter.into()))
        .map_err(|err| {
            YorishiroError::invalid_input(
                "filter is not a JSON object",
                format!("filter must be a JSON object, e.g. {{\"status\":\"active\"}}: {err}"),
            )
        })
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct EntityTypePath<T0> {
    pub entity_type: T0,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct ForkIdPath<T0> {
    pub fork_id: T0,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct GroupIdPath<T0> {
    pub group_id: T0,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct GroupIdPolicyIdPath<T0, T1> {
    pub group_id: T0,
    pub policy_id: T1,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct GroupIdUserIdPath<T0, T1> {
    pub group_id: T0,
    pub user_id: T1,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct EntityIdPath<T> {
    pub entity_id: T,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct PolicyIdPath<T> {
    pub policy_id: T,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct RelationIdPath<T> {
    pub relation_id: T,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct TemplateIdPath<T> {
    pub template_id: T,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct WorkspaceIdPath<T> {
    pub workspace_id: T,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct ImportJobIdPath {
    pub import_job_id: uuid::Uuid,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct MigrationJobIdPath<T = uuid::Uuid> {
    pub migration_job_id: T,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct SchemaIdPath<T0> {
    pub schema_id: T0,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct UserIdPath<T0> {
    pub user_id: T0,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct UserIdPolicyIdPath<T0, T1> {
    pub user_id: T0,
    pub policy_id: T1,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct RoleIdPath<T0> {
    pub role_id: T0,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct RoleIdPolicyIdPath<T0, T1> {
    pub role_id: T0,
    pub policy_id: T1,
}
