use crate::error::OptionExt;

use crate::error::YorishiroError;
use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;

pub struct BuiltinTemplate {
    pub id: &'static str,
    source: &'static str,
}

pub const TEMPLATES: &[BuiltinTemplate] = &[
    BuiltinTemplate {
        id: "general-notes",
        source: include_str!("../templates/general-notes.json"),
    },
    BuiltinTemplate {
        id: "task-management",
        source: include_str!("../templates/task-management.json"),
    },
    BuiltinTemplate {
        id: "creative-writing",
        source: include_str!("../templates/creative-writing.json"),
    },
    BuiltinTemplate {
        id: "trpg-campaign",
        source: include_str!("../templates/trpg-campaign.json"),
    },
    BuiltinTemplate {
        id: "game-dev-lore",
        source: include_str!("../templates/game-dev-lore.json"),
    },
    BuiltinTemplate {
        id: "research-knowledge-base",
        source: include_str!("../templates/research-knowledge-base.json"),
    },
    BuiltinTemplate {
        id: "worldbuilding",
        source: include_str!("../templates/worldbuilding.json"),
    },
    BuiltinTemplate {
        id: "software-adr",
        source: include_str!("../templates/software-adr.json"),
    },
];

/// Summary of an official template, as `seed_official_templates` publishes it.
#[derive(Clone)]
pub struct TemplateSummary {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(serde::Deserialize)]
struct EmbeddedTemplate {
    id: String,
    #[serde(flatten)]
    definition: MetaSchemaDefinition,
}

fn parse_embedded(template: &BuiltinTemplate) -> EmbeddedTemplate {
    serde_json::from_str(template.source)
        .unwrap_or_else(|err| panic!("built-in template '{}' failed to parse: {err}", template.id))
}

///
/// # Panics
/// Panics if an internal invariant required by this operation is violated.
#[must_use]
pub fn parse(template: &BuiltinTemplate) -> MetaSchemaDefinition {
    parse_embedded(template).definition
}

#[must_use]
pub fn list_templates() -> Vec<TemplateSummary> {
    TEMPLATES
        .iter()
        .map(parse_embedded)
        .map(|embedded| TemplateSummary {
            id: embedded.id,
            name: embedded.definition.name,
            description: embedded.definition.description,
        })
        .collect()
}

pub fn get_template(id: &str) -> Result<MetaSchemaDefinition, YorishiroError> {
    TEMPLATES
        .iter()
        .map(parse_embedded)
        .find(|template| template.id == id)
        .map(|template| template.definition)
        .or_not_found(format!("no template named '{id}'"))
}
