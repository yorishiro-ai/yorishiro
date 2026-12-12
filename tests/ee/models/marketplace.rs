use chrono::Utc;
use serde_json::json;
use uuid::Uuid;
use yorishiro::edition::ee::models::marketplace::{
    PublishVersionRequest, TemplateVersionRecord, TemplateVersionStatus,
};
use yorishiro::models::_entities::template_versions;

#[test]
fn persisted_version_status_maps_to_the_record() {
    for (status, wire) in [
        (TemplateVersionStatus::Draft, "draft"),
        (TemplateVersionStatus::Pre, "pre"),
        (TemplateVersionStatus::Stable, "stable"),
    ] {
        let record = TemplateVersionRecord::try_from(template_versions::Model {
            id: Uuid::new_v4(),
            template_id: Uuid::new_v4(),
            version: 1,
            definition: json!({}),
            changelog: None,
            status: wire.to_string(),
            created_by: None,
            created_at: Utc::now().fixed_offset(),
            source_schema_id: None,
            source_tenant_id: None,
            source_schema_name: None,
        })
        .unwrap();
        assert_eq!(record.status, status);
    }

    let request: PublishVersionRequest =
        serde_json::from_value(json!({"definition": {}, "status": "pre"})).unwrap();
    assert_eq!(request.status, TemplateVersionStatus::Pre);
}
