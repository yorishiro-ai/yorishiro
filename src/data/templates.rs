use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;
use uuid::Uuid;

struct BuiltinTemplate {
    slug: &'static str,
    source: &'static str,
}

const TEMPLATES: &[BuiltinTemplate] = &[
    BuiltinTemplate {
        slug: "general-notes",
        source: include_str!("../templates/general-notes.json"),
    },
    BuiltinTemplate {
        slug: "task-management",
        source: include_str!("../templates/task-management.json"),
    },
    BuiltinTemplate {
        slug: "creative-writing",
        source: include_str!("../templates/creative-writing.json"),
    },
    BuiltinTemplate {
        slug: "trpg-campaign",
        source: include_str!("../templates/trpg-campaign.json"),
    },
    BuiltinTemplate {
        slug: "game-dev-lore",
        source: include_str!("../templates/game-dev-lore.json"),
    },
    BuiltinTemplate {
        slug: "research-knowledge-base",
        source: include_str!("../templates/research-knowledge-base.json"),
    },
    BuiltinTemplate {
        slug: "software-adr",
        source: include_str!("../templates/software-adr.json"),
    },
    BuiltinTemplate {
        slug: "agent-memory",
        source: include_str!("../templates/agent-memory.json"),
    },
    BuiltinTemplate {
        slug: "content-cms",
        source: include_str!("../templates/content-cms.json"),
    },
    BuiltinTemplate {
        slug: "support-knowledge",
        source: include_str!("../templates/support-knowledge.json"),
    },
    BuiltinTemplate {
        slug: "operations-runbook",
        source: include_str!("../templates/operations-runbook.json"),
    },
    BuiltinTemplate {
        slug: "learning-journal",
        source: include_str!("../templates/learning-journal.json"),
    },
    BuiltinTemplate {
        slug: "meeting-assistant",
        source: include_str!("../templates/meeting-assistant.json"),
    },
    BuiltinTemplate {
        slug: "observation-records",
        source: include_str!("../templates/observation-records.json"),
    },
];

#[derive(serde::Deserialize)]
pub(crate) struct EmbeddedTemplate {
    pub(crate) id: Uuid,
    #[serde(flatten)]
    pub(crate) definition: MetaSchemaDefinition,
}

pub(crate) fn templates() -> impl Iterator<Item = EmbeddedTemplate> {
    TEMPLATES.iter().map(|template| {
        serde_json::from_str(template.source).unwrap_or_else(|err| {
            panic!(
                "built-in template '{}' failed to parse: {err}",
                template.slug
            )
        })
    })
}
