mod local;
mod model_fetch;
mod openai;

use serial_test::serial;
use yorishiro::data::settings::Settings;
use yorishiro::services::embedding::{build_embedding_provider, deployment_embedding_metadata};

fn local_settings(local_model: &str, dimensions: usize) -> Settings {
    serde_json::from_value(serde_json::json!({
        "max_tenants": 1,
        "embedding": {
            "provider": "local", "dimensions": dimensions, "base_url": null, "api_key": "",
            "model": null, "send_dimensions_param": false,
            "local_model": local_model, "local_max_sequence_length": 512
        },
        "rate_limit": {
            "auth_max_requests": 10, "auth_window_seconds": 60, "search_tokens_per_minute": 100_000
        },
        "db_load_guard": { "threshold": 0, "sustain_seconds": 30, "poll_seconds": 5 }
    }))
    .expect("settings")
}

async fn local_error(settings: &Settings) -> String {
    match build_embedding_provider(settings).await {
        Ok(_) => panic!("the local provider must refuse this configuration"),
        Err(error) => error.to_string(),
    }
}

#[tokio::test]
#[serial(process_environment)]
async fn an_unknown_local_model_is_refused_at_boot() {
    let unknown = local_error(&local_settings("typo-model", 768)).await;
    assert!(unknown.contains("typo-model"), "{unknown}");
    assert!(unknown.contains("multilingual-e5-base"), "{unknown}");
}

#[tokio::test]
#[serial(process_environment)]
async fn a_dimension_the_selected_model_does_not_produce_is_refused_at_boot() {
    let message = local_error(&local_settings("multilingual-e5-base", 1024)).await;

    assert!(message.contains("1024"), "{message}");
}

#[test]
fn deployment_metadata_matches_provider_resolution_without_loading_provider() {
    let config = config_with_embedding(serde_json::json!({
        "provider": "none",
        "dimensions": 1024,
        "base_url": "http://embedding.test",
        "api_key": "",
        "model": "external-model",
        "send_dimensions_param": false,
        "query_instruction": "query only: ",
        "document_prefix": "passage: ",
        "local_model": "unused",
        "local_max_sequence_length": 512
    }));
    let settings = config.settings::<Settings>().unwrap();
    let metadata = deployment_embedding_metadata(&settings)
        .unwrap()
        .expect("URL and model select the external provider before the provider enum");
    assert_eq!(metadata.model, "external-model");
    assert_eq!(metadata.dimensions, 1024);
    assert_eq!(metadata.document_prefix, "passage: ");
    for (dimensions, valid) in [(0, false), (4096, true), (4097, false)] {
        let settings = config_with_embedding(serde_json::json!({
            "provider":"openai", "dimensions":dimensions,
            "base_url":"http://embedding.test", "model":"external-model",
            "api_key":"", "send_dimensions_param":false,
            "local_model":"unused", "local_max_sequence_length":512
        }))
        .settings::<Settings>()
        .unwrap();
        assert_eq!(deployment_embedding_metadata(&settings).is_ok(), valid);
    }
}

#[test]
fn disabled_deployment_has_no_effective_metadata() {
    let settings = config_with_embedding(serde_json::json!({
        "provider": "none",
        "dimensions": 768,
        "base_url": null,
        "api_key": "",
        "model": null,
        "send_dimensions_param": false,
        "local_model": "unused",
        "local_max_sequence_length": 512
    }))
    .settings::<Settings>()
    .unwrap();
    assert!(deployment_embedding_metadata(&settings).unwrap().is_none());
}

#[test]
fn local_metadata_uses_provider_model_id_and_declared_width() {
    let settings = config_with_embedding(serde_json::json!({
        "provider": "local",
        "dimensions": 768,
        "base_url": null,
        "api_key": "",
        "model": null,
        "send_dimensions_param": false,
        "local_model": "multilingual-e5-base",
        "local_max_sequence_length": 512
    }))
    .settings::<Settings>()
    .unwrap();
    let metadata = deployment_embedding_metadata(&settings)
        .unwrap()
        .expect("development settings select local provider");
    assert_eq!(metadata.model, "intfloat/multilingual-e5-base");
    assert_eq!(metadata.dimensions, 768);
}

fn config_with_embedding(embedding: serde_json::Value) -> loco_rs::config::Config {
    let mut config = yorishiro::data::config::load(&loco_rs::environment::Environment::Test)
        .expect("load test settings");
    config.settings.as_mut().unwrap()["embedding"] = embedding;
    config
}
