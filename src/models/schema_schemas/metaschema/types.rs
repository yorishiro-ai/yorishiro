//! The data types of a metaschema definition: entity types, relation types and field definitions.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::db_enum::db_enum;

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MetaSchemaDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub entity_types: BTreeMap<String, EntityTypeDef>,
    #[serde(default)]
    pub relation_types: BTreeMap<String, RelationTypeDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EntityTypeDef {
    #[serde(default)]
    pub description: Option<String>,
    pub fields: BTreeMap<String, FieldDef>,
    /// A JSON containment filter that `search_entities` applies to this type when the caller names the type and passes no `filter`.
    /// For example `{"status": "active"}` keeps archived records out of ordinary searches.
    /// Listing is unaffected, and a search can turn it off with `default_filter=false`.
    #[serde(
        default,
        rename = "x-search-default-filter",
        skip_serializing_if = "Option::is_none"
    )]
    pub search_default_filter: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RelationTypeDef {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub description: Option<String>,
}

db_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FieldTypeName {
        String = "string",
        Number = "number",
        Integer = "integer",
        Boolean = "boolean",
        Array = "array",
        Object = "object",
    }
}

db_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ArrayItemType {
        String = "string",
        Object = "object",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArrayItems {
    pub r#type: ArrayItemType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<BTreeMap<String, FieldDef>>,
}

/// Require a field when a sibling string field equals the given value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequiredWhen {
    pub field: String,
    pub equals: String,
}

/// Field definition using standard JSON Schema keywords.
/// Unknown attributes are preserved in `extra`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FieldDef {
    pub r#type: FieldTypeName,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_when: Option<RequiredWhen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, rename = "enum", skip_serializing_if = "Option::is_none")]
    pub enum_values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<f64>,
    #[serde(default, rename = "minLength", skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u64>,
    #[serde(default, rename = "maxLength", skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, rename = "minItems", skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u64>,
    #[serde(default, rename = "maxItems", skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u64>,
    #[serde(
        default,
        rename = "uniqueItems",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub unique_items: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<ArrayItems>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<BTreeMap<String, Self>>,
    #[serde(
        default,
        rename = "x-embed",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub x_embed: bool,
    /// Set to false on a top-level field whose changes should not make a relation to the entity stale, such as a last-seen time.
    /// Omitted or true keeps the default: any change counts.
    #[serde(default, rename = "x-stale", skip_serializing_if = "Option::is_none")]
    pub x_stale: Option<bool>,
    /// What leaving this field out means, such as `not judged yet`.
    /// Once declared, later versions cannot change or remove it while the field exists.
    #[serde(
        default,
        rename = "x-omitted-means",
        skip_serializing_if = "Option::is_none"
    )]
    pub x_omitted_means: Option<String>,
    #[serde(default, rename = "x-ui", skip_serializing_if = "Option::is_none")]
    pub x_ui: Option<Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl EntityTypeDef {
    /// Whether any top-level field opts out of making relations stale.
    pub(crate) fn has_stale_exempt_fields(&self) -> bool {
        self.fields
            .values()
            .any(|field| field.x_stale == Some(false))
    }

    /// Whether `new` differs from `old` in a field that counts for staleness: any top-level key not marked `x-stale: false`.
    pub(crate) fn changes_staleness(&self, old: &Value, new: &Value) -> bool {
        let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
            return old != new;
        };
        old.keys().chain(new.keys()).any(|key| {
            self.fields
                .get(key)
                .is_none_or(|field| field.x_stale != Some(false))
                && old.get(key) != new.get(key)
        })
    }
}

impl FieldDef {
    pub(crate) fn is_required_in(&self, object: &serde_json::Map<String, Value>) -> bool {
        self.required
            || self.required_when.as_ref().is_some_and(|rule| {
                object.get(&rule.field).and_then(Value::as_str) == Some(rule.equals.as_str())
            })
    }
}
