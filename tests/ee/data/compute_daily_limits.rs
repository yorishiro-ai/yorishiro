use yorishiro::edition::ee::data::compute_daily_limits::DailyTokenLimits;

#[tokio::test]
async fn a_yaml_mapping_with_unquoted_tenant_ids_is_still_read() {
    let _environment = crate::EnvironmentRead::enter();
    let mut config = yorishiro::data::config::load(&loco_rs::environment::Environment::Test)
        .expect("test configuration");
    let mut parse = |text: &str| {
        config
            .initializers
            .get_or_insert_with(Default::default)
            .insert("compute_daily_token_limits".into(), text.into());
        DailyTokenLimits::from_config(&config).map(|_| ())
    };

    parse("{00000000-0000-0000-0000-000000000001: 100}").expect("YAML form");
    parse(r#"{"00000000-0000-0000-0000-000000000001": 100}"#).expect("JSON form");
    // The values are read, not skipped.
    let error = parse("{00000000-0000-0000-0000-000000000001: -1}").unwrap_err();
    assert!(error.to_string().contains("nonnegative"), "{error}");
}
