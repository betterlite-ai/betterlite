#![cfg(test)]

use std::collections::BTreeMap;
use std::fs::{read, read_dir};
use std::io::Error;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

const FIXTURE_DIR: &str = "/srv/prompts/fixtures";

fn load(source: &str) -> Result<Option<String>, ConfigError> {
    let lookup = BTreeMap::from([(
        String::from("PROMPT_FIXTURE_DIR"),
        String::from(FIXTURE_DIR),
    )]);
    let config = ConfigLoader { lookup }.load(source)?;
    Ok(config.sections.prompt_runtime.global_prompt_directory)
}

#[test]
fn loads_global_prompt_directory() {
    let directory = load("litellm_settings:\n  global_prompt_directory: ./prompts\n").unwrap();
    assert_eq!(directory.as_deref(), Some("./prompts"));
}

#[rstest]
#[case::empty_config("{}\n", None)]
#[case::absent("litellm_settings: {}\n", None)]
#[case::null("litellm_settings:\n  global_prompt_directory: null\n", None)]
#[case::empty("litellm_settings:\n  global_prompt_directory: ''\n", Some(""))]
#[case::current_directory("litellm_settings:\n  global_prompt_directory: '.'\n", Some("."))]
#[case::environment_reference(
    "litellm_settings:\n  global_prompt_directory: os.environ/PROMPT_FIXTURE_DIR\n",
    Some(FIXTURE_DIR)
)]
fn reads_the_directory_setting(#[case] source: &str, #[case] expected: Option<&str>) {
    assert_eq!(load(source).unwrap().as_deref(), expected);
}

#[test]
fn a_missing_environment_reference_names_the_setting() {
    let error = load("litellm_settings:\n  global_prompt_directory: os.environ/PROMPT_MISSING\n")
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigError::MissingEnvironment { variable, path }
                if variable == "PROMPT_MISSING" && path == "litellm_settings.global_prompt_directory"
        ),
        "{error}"
    );
}

#[rstest]
#[case::list("[prompts]")]
#[case::mapping("{path: prompts}")]
fn a_wrong_type_names_the_setting(#[case] value: &str) {
    let error = load(&format!(
        "litellm_settings:\n  global_prompt_directory: {value}\n"
    ))
    .unwrap_err();
    assert!(!matches!(error, ConfigError::Unsupported { .. }), "{error}");
    assert!(
        error.to_string().contains("global_prompt_directory"),
        "{error}"
    );
}

#[test]
fn replay_prompt_runtime_corpus() {
    read_dir("fuzz/corpus/prompt_runtime")
        .unwrap()
        .try_for_each(|entry_result| {
            let entry = entry_result?;
            let bytes = read(entry.path())?;
            if let Ok(source) = String::from_utf8(bytes) {
                let _loaded = ConfigLoader {
                    lookup: BTreeMap::<String, String>::new(),
                }
                .load(&source);
            }
            Ok::<(), Error>(())
        })
        .unwrap();
}

#[test]
fn accepts_prompt_deployment_defaults() {
    let source = "model_list:\n  - model_name: prompts\n    litellm_params:\n      model: gitlab/writer\n      prompt_id: greeting\n      prompt_variables: {name: Ada}\n      prompt_label: release\n      prompt_version: 2\n      litellm_system_prompt: Answer briefly.\n";
    assert_eq!(load(source).unwrap(), None);
    let invalid = source.replace("{name: Ada}", "[Ada]");
    let error = load(&invalid).unwrap_err();
    assert!(error.to_string().contains("prompt_variables"), "{error}");
}
