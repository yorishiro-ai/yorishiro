use yorishiro::data::settings::Settings;

fn settings() -> serde_json::Value {
    serde_json::json!({
        "max_tenants": 1,
        "embedding": {
            "provider": "local",
            "dimensions": 768,
            "base_url": null,
            "api_key": "",
            "model": null,
            "send_dimensions_param": false,
            "local_model": "multilingual-e5-base",
            "local_max_sequence_length": 512
        },
        "rate_limit": {
            "auth_max_requests": 10,
            "auth_window_seconds": 60,
            "search_tokens_per_minute": 100_000
        },
        "db_load_guard": {
            "threshold": 0,
            "sustain_seconds": 30,
            "poll_seconds": 5
        }
    })
}

#[test]
fn timezone_defaults_to_utc_and_accepts_strict_iana_names() {
    let parsed: Settings = serde_json::from_value(settings()).unwrap();
    assert_eq!(parsed.timezone, chrono_tz::UTC);

    let mut tokyo = settings();
    tokyo["timezone"] = "Asia/Tokyo".into();
    assert_eq!(
        serde_json::from_value::<Settings>(tokyo).unwrap().timezone,
        chrono_tz::Asia::Tokyo
    );

    let mut invalid = settings();
    invalid["timezone"] = "Not/A_Zone".into();
    let Err(error) = serde_json::from_value::<Settings>(invalid) else {
        panic!("invalid time zone was accepted");
    };
    assert!(error.to_string().contains("settings.timezone"));
}

#[test]
fn config_validation_rejects_invalid_timezone_and_accepts_valid_aliases() {
    for valid in ["UTC", "Etc/UTC", "Asia/Tokyo", "America/New_York"] {
        assert!(yorishiro::data::config::validate(&config_for_timezone(valid)).is_ok());
    }
    for invalid in ["local", "PST", "+09:00", "Not/A_Zone"] {
        assert!(yorishiro::data::config::validate(&config_for_timezone(invalid)).is_err());
    }
}

fn config_for_timezone(timezone: &str) -> loco_rs::config::Config {
    let mut config = crate::sqlite_fixture_config("sqlite::memory:");
    config.settings.as_mut().unwrap()["timezone"] = timezone.into();
    config
}

#[test]
fn embedding_query_timeout_defaults_and_validates() {
    let parsed: Settings = serde_json::from_value(settings()).unwrap();
    assert_eq!(parsed.embedding.query_timeout_ms, 15_000);

    let mut config = config_for_timezone("UTC");
    for timeout_ms in [1, 120_000, 0, 120_001] {
        config.settings.as_mut().unwrap()["embedding"]["query_timeout_ms"] = timeout_ms.into();
        let result = yorishiro::data::config::validate(&config);
        if (1..=120_000).contains(&timeout_ms) {
            result.unwrap();
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("settings.embedding.query_timeout_ms")
            );
        }
    }
}

#[test]
fn deployment_embedding_dimensions_must_fit_the_vector_limit() {
    let mut config = config_for_timezone("UTC");
    for dimensions in [1, 4096] {
        config.settings.as_mut().unwrap()["embedding"]["dimensions"] = dimensions.into();
        yorishiro::data::config::validate(&config).unwrap();
    }
    for dimensions in [0, 4097] {
        config.settings.as_mut().unwrap()["embedding"]["dimensions"] = dimensions.into();
        let error = yorishiro::data::config::validate(&config).unwrap_err();
        assert!(error.to_string().contains("settings.embedding.dimensions"));
    }
}

#[test]
fn enabled_request_timeout_must_outlast_the_embedding_query_wait() {
    use loco_rs::controller::middleware::timeout::TimeOut;

    let mut config = config_for_timezone("UTC");
    config.settings.as_mut().unwrap()["embedding"]["query_timeout_ms"] = 15_000.into();
    config.server.middlewares.timeout_request = None;
    yorishiro::data::config::validate(&config).unwrap();
    for (enable, timeout, valid) in [
        (false, 14_999, true),
        (true, 14_999, false),
        (true, 15_000, false),
        (true, 15_001, true),
    ] {
        config.server.middlewares.timeout_request = Some(TimeOut { enable, timeout });
        let result = yorishiro::data::config::validate(&config);
        if valid {
            result.unwrap();
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("server.middlewares.timeout_request.timeout"));
            assert!(error.contains("settings.embedding.query_timeout_ms"));
        }
    }
}

#[test]
fn dispatch_timing_is_validated_before_workers_start() {
    for timing in [
        serde_json::json!({}),
        serde_json::json!({"poll_interval_ms": 25, "enqueue_timeout_ms": 100, "claim_lease_seconds": 1}),
    ] {
        let mut config = config_for_timezone("UTC");
        config.settings.as_mut().unwrap()["dispatch"] = timing;
        assert!(yorishiro::data::config::validate(&config).is_ok());
    }
    for timing in [
        serde_json::json!({"poll_interval_ms": 0}),
        serde_json::json!({"enqueue_timeout_ms": 0}),
        serde_json::json!({"publish_concurrency": 0}),
        serde_json::json!({"claim_lease_seconds": 0}),
        serde_json::json!({"claim_lease_seconds": 5}),
        serde_json::json!({"claim_lease_seconds": 1, "enqueue_timeout_ms": 1001}),
        serde_json::json!({"poll_interval_ms": -1}),
        serde_json::json!({"obsolete": 1}),
    ] {
        let mut config = config_for_timezone("UTC");
        config.settings.as_mut().unwrap()["dispatch"] = timing.clone();
        assert!(
            yorishiro::data::config::validate(&config).is_err(),
            "{timing}"
        );
    }
}
