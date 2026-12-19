use std::collections::BTreeMap;

use betterlite_redact::structured::REDACTED;
use rust_decimal::Decimal;

use crate::lifespan::config_source::{self, ConfigSource, ConfigSourceError};

use super::write_file;

#[test]
fn config_file_path_names_an_existing_yaml_file() {
    let directory = tempfile::tempdir().unwrap();
    let yaml = write_file(&directory, "config.yaml", "model_list: []\n");
    let json = write_file(&directory, "config.json", "{}");
    let with_yaml = BTreeMap::from([
        ("CONFIG_FILE_PATH".to_owned(), yaml.clone()),
        ("WORKER_CONFIG".to_owned(), "worker.yaml".to_owned()),
    ]);
    assert_eq!(
        config_source::resolve(&with_yaml).unwrap(),
        ConfigSource::ConfigFile(yaml)
    );
    let with_json = BTreeMap::from([("CONFIG_FILE_PATH".to_owned(), json)]);
    assert_eq!(
        config_source::resolve(&with_json).unwrap(),
        ConfigSource::None
    );
    let missing = BTreeMap::from([(
        "CONFIG_FILE_PATH".to_owned(),
        "/nonexistent/betterlite-config.yaml".to_owned(),
    )]);
    assert_eq!(
        config_source::resolve(&missing).unwrap(),
        ConfigSource::None
    );
}

#[test]
fn a_bucket_name_loads_any_worker_config_string() {
    let directory = tempfile::tempdir().unwrap();
    let yaml = write_file(&directory, "config.yaml", "model_list: []\n");
    let string_worker = BTreeMap::from([
        ("WORKER_CONFIG".to_owned(), "configuration.yaml".to_owned()),
        ("LITELLM_CONFIG_BUCKET_NAME".to_owned(), "bucket".to_owned()),
    ]);
    assert_eq!(
        config_source::resolve(&string_worker).unwrap(),
        ConfigSource::Bucket
    );
    let config_path = BTreeMap::from([
        ("CONFIG_FILE_PATH".to_owned(), yaml),
        ("LITELLM_CONFIG_BUCKET_NAME".to_owned(), "bucket".to_owned()),
    ]);
    assert_eq!(
        config_source::resolve(&config_path).unwrap(),
        ConfigSource::Bucket
    );
    let bucket_alone =
        BTreeMap::from([("LITELLM_CONFIG_BUCKET_NAME".to_owned(), "bucket".to_owned())]);
    assert_eq!(
        config_source::resolve(&bucket_alone).unwrap(),
        ConfigSource::None
    );
}

#[test]
fn worker_config_names_a_yaml_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_file(&directory, "worker.yaml", "model_list: []\n");
    let environment = BTreeMap::from([("WORKER_CONFIG".to_owned(), path.clone())]);
    assert_eq!(
        config_source::resolve(&environment).unwrap(),
        ConfigSource::WorkerFile(path)
    );
}

#[test]
fn worker_config_json_object_loses_the_telemetry_key() {
    let environment = BTreeMap::from([(
        "WORKER_CONFIG".to_owned(),
        r#"{"model": "gpt-cli", "max_budget": 12.5, "telemetry": true}"#.to_owned(),
    )]);
    let resolved = config_source::resolve(&environment).unwrap();
    let ConfigSource::WorkerObject(values) = resolved else {
        panic!("a JSON object should become initialize() arguments");
    };
    assert_eq!(values.model.as_deref(), Some("gpt-cli"));
    assert_eq!(values.max_budget, Some(Decimal::new(125, 1)));
}

#[test]
fn worker_config_object_rejects_unknown_keys_and_bad_json() {
    let unknown = BTreeMap::from([("WORKER_CONFIG".to_owned(), r#"{"bogus": 1}"#.to_owned())]);
    assert!(matches!(
        config_source::resolve(&unknown),
        Err(ConfigSourceError::Shape { .. })
    ));
    let bad = BTreeMap::from([("WORKER_CONFIG".to_owned(), "not json".to_owned())]);
    assert!(matches!(
        config_source::resolve(&bad),
        Err(ConfigSourceError::Json { .. })
    ));
    let list = BTreeMap::from([("WORKER_CONFIG".to_owned(), "[1]".to_owned())]);
    assert_eq!(config_source::resolve(&list).unwrap(), ConfigSource::None);
}

#[test]
fn worker_config_logging_redacts_secret_values() {
    let text = config_source::redact_worker_config(Some(
        r#"{"model": "gpt-cli", "password": "sk-hidden"}"#,
    ))
    .unwrap();
    assert!(text.contains(REDACTED));
    assert!(!text.contains("sk-hidden"));
    assert_eq!(
        config_source::redact_worker_config(Some("[1]")).unwrap(),
        "[1]"
    );
    assert_eq!(
        config_source::redact_worker_config(Some("not json")).unwrap(),
        "not json"
    );
    assert_eq!(config_source::redact_worker_config(None), None);
}
