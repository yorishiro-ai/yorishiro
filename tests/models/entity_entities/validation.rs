use yorishiro::models::entity_entities;

#[test]
fn a_cached_validator_follows_the_definition_it_was_built_from() {
    use yorishiro::models::schema_schemas::metaschema::EntityTypeDef;
    let definition = |max_length: u64| -> EntityTypeDef {
        serde_json::from_value(
            serde_json::json!({"fields":{"title":{"type":"string","maxLength":max_length}}}),
        )
        .unwrap()
    };
    let data = serde_json::json!({"title":"abcde"});
    assert!(entity_entities::validate_data(&definition(3), &data).is_err());
    assert!(entity_entities::validate_data(&definition(10), &data).is_ok());
    assert!(entity_entities::validate_data(&definition(3), &data).is_err());
}
