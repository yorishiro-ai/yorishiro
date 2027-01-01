//! The metaschema: the definition language for entity and relation types, with its validation, JSON Schema projection and compatibility diff.

mod embedding_fields;
mod projection;
mod types;
mod validate;
mod versioning;

pub(crate) use embedding_fields::embedding_fields;
pub use projection::entity_type_to_json_schema;
pub use types::ArrayItemType;
pub use types::{
    ArrayItems, EntityTypeDef, FieldDef, FieldTypeName, MetaSchemaDefinition, RelationTypeDef,
    RequiredWhen,
};
pub use validate::validate_definition;
pub(crate) use versioning::redeclared_omissions;
pub use versioning::{VersioningDiff, diff};

#[doc(hidden)]
pub use validate::MAX_OBJECT_DEPTH;
