#![cfg(test)]

use super::{Raw, Settings};
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::Section as _;
use betterlite_env::EnvError;
use rstest::rstest;
use std::collections::BTreeMap;

fn load(fields: &str, global: &str, environment: &BTreeMap<String, String>) -> Settings {
    let deployment = if fields.is_empty() {
        "model_list:\n- model_name: unit\n  litellm_params: {model: bedrock/unit}\n".to_owned()
    } else {
        format!(
            "model_list:\n- model_name: unit\n  litellm_params: {{model: bedrock/unit, {fields}}}\n"
        )
    };
    let settings = if global.is_empty() {
        String::new()
    } else {
        format!("litellm_settings: {{{global}}}\n")
    };
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&format!("{deployment}{settings}"))
    .unwrap()
    .sections
    .bedrock_invoke_request
}

#[rstest]
#[case::loads_custom_prompt_dict("custom_prompt_dict", "{\"unit\": {\"roles\": {}}}", "")]
#[case::loads_hf_model_name("hf_model_name", "\"local/template\"", "")]
#[case::loads_amazoncoherechatconfig_documents("documents", "[]", "[{\"title\":\"global\"}]")]
#[case::loads_amazoncoherechatconfig_search_queries_only("search_queries_only", "false", "true")]
#[case::loads_amazoncoherechatconfig_preamble("preamble", "\"\"", "\"global\"")]
#[case::loads_amazoncoherechatconfig_max_tokens("max_tokens", "0", "32")]
#[case::loads_amazoncoherechatconfig_temperature("temperature", "0", "0.7")]
#[case::loads_amazoncoherechatconfig_p("p", "0", "0.9")]
#[case::loads_amazoncoherechatconfig_k("k", "0", "40")]
#[case::loads_amazoncoherechatconfig_prompt_truncation("prompt_truncation", "\"\"", "\"AUTO\"")]
#[case::loads_amazoncoherechatconfig_frequency_penalty("frequency_penalty", "0", "0.3")]
#[case::loads_amazoncoherechatconfig_presence_penalty("presence_penalty", "0", "0.2")]
#[case::loads_amazoncoherechatconfig_seed("seed", "0", "42")]
#[case::loads_amazoncoherechatconfig_return_prompt("return_prompt", "false", "true")]
#[case::loads_amazoncoherechatconfig_stop_sequences("stop_sequences", "[]", "[\"END\"]")]
#[case::loads_amazoncoherechatconfig_raw_prompting("raw_prompting", "false", "true")]
fn bedrock_invoke_request_config_cases(
    #[case] key: &str,
    #[case] explicit: &str,
    #[case] fallback: &str,
) {
    if matches!(key, "custom_prompt_dict" | "hf_model_name") {
        prompts(key, explicit);
        return;
    }
    let environment = BTreeMap::new();
    let blank = load("", "", &environment);
    assert_eq!(
        blank.resolve(0).cohere,
        super::values::CohereValues::default()
    );
    // A deployment value wins over the global default.
    let configured = load(
        &format!("{key}: {explicit}"),
        &format!("{key}: {fallback}"),
        &environment,
    );
    let expected = serde_json::from_str(&format!("{{\"{key}\":{explicit}}}")).unwrap();
    assert_eq!(configured.resolve(0).cohere, expected);
    // A deployment without the key falls back to the global default.
    let global = serde_json::from_str(&format!("{{\"{key}\":{fallback}}}")).unwrap();
    assert_eq!(configured.resolve(1).cohere, global);
    // An explicit null is the same as an absent deployment value.
    let null = load(
        &format!("{key}: null"),
        &format!("{key}: {fallback}"),
        &environment,
    );
    assert_eq!(null.resolve(0).cohere, global);
    // Other sections require a list here, so the scalar reference has a separate section test.
    if key == "stop_sequences" {
        return;
    }
    let reference = format!("{key}: os.environ/VALUE");
    let variables = BTreeMap::from([("VALUE".to_owned(), fallback.trim_matches('"').to_owned())]);
    assert_eq!(load(&reference, "", &variables).resolve(0).cohere, global);
    let empty = BTreeMap::from([("VALUE".to_owned(), String::new())]);
    let unset = load(&reference, &format!("{key}: {fallback}"), &empty);
    assert_eq!(unset.resolve(0).cohere, global);
}

fn prompts(key: &str, value: &str) {
    let empty = load("", "", &BTreeMap::new()).resolve(0);
    assert!(empty.custom_prompt_dict.is_empty());
    assert_eq!(empty.hf_model_name, None);
    let configured = load(&format!("{key}: {value}"), "", &BTreeMap::new()).resolve(0);
    let expected = serde_json::from_str(&format!("{{\"{key}\":{value}}}")).unwrap();
    assert_eq!(configured, expected);
    let reference = format!("{key}: os.environ/VALUE");
    let variables = BTreeMap::from([("VALUE".to_owned(), value.trim_matches('"').to_owned())]);
    assert_eq!(load(&reference, "", &variables).resolve(0), expected);
    let unset = BTreeMap::from([("VALUE".to_owned(), String::new())]);
    assert_eq!(load(&reference, "", &unset).resolve(0), empty);
    // custom_prompt_dict and hf_model_name are deployment inputs, so a global key is unsupported.
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("litellm_settings: {{{key}: {value}}}"))
    .unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected an unsupported key error");
    };
    assert_eq!(paths, [format!("litellm_settings.{key}")]);
}

#[test]
fn resolves_an_environment_reference() {
    let environment = BTreeMap::from([("TOKENS".to_owned(), "0.4".to_owned())]);
    let configured = load("temperature: os.environ/TOKENS", "", &environment).resolve(0);
    let expected = serde_json::from_str("{\"temperature\":0.4}").unwrap();
    assert_eq!(configured.cohere, expected);
}

#[test]
fn resolves_stop_sequences_environment_reference() {
    let (raw, _) = Raw::parse(
        "litellm_settings: {stop_sequences: os.environ/STOPS}
model_list:
- litellm_params: {stop_sequences: []}
- litellm_params: {stop_sequences: os.environ/LOCAL}
- litellm_params: {stop_sequences: os.environ/EMPTY}
",
    )
    .unwrap();
    let environment = BTreeMap::from([
        ("STOPS".to_owned(), "[\"END\"]".to_owned()),
        ("LOCAL".to_owned(), "[\"STOP\"]".to_owned()),
        ("EMPTY".to_owned(), String::new()),
    ]);
    let settings = raw.convert(&environment).unwrap();
    assert_eq!(settings.resolve(0).cohere.stop_sequences, Some(Vec::new()));
    assert_eq!(
        settings.resolve(1).cohere.stop_sequences,
        Some(vec!["STOP".to_owned()])
    );
    assert_eq!(
        settings.resolve(2).cohere.stop_sequences,
        Some(vec!["END".to_owned()])
    );
}

#[test]
fn reports_a_missing_environment_reference() {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:\n- model_name: unit\n  litellm_params: {model: bedrock/unit, max_tokens: os.environ/ABSENT}\n",
    )
    .unwrap_err();
    let ConfigError::MissingEnvironment { variable, .. } = error else {
        panic!("expected a missing environment error");
    };
    assert_eq!(variable, "ABSENT");
}

#[test]
fn reads_the_shared_environment_spellings() {
    let environment = BTreeMap::from([
        ("FLAG".to_owned(), "yes".to_owned()),
        ("TOKENS".to_owned(), "1".to_owned()),
    ]);
    let configured = load(
        "search_queries_only: os.environ/FLAG, temperature: os.environ/TOKENS",
        "",
        &environment,
    )
    .resolve(0);
    let expected =
        serde_json::from_str("{\"search_queries_only\":true,\"temperature\":1}").unwrap();
    assert_eq!(configured.cohere, expected);
}

#[test]
fn reports_an_invalid_environment_spelling() {
    let error = ConfigLoader {
        lookup: BTreeMap::from([("FLAG".to_owned(), "maybe".to_owned())]),
    }
    .load(
        "model_list:\n- model_name: unit\n  litellm_params: {model: bedrock/unit, raw_prompting: os.environ/FLAG}\n",
    )
    .unwrap_err();
    let ConfigError::Environment { source } = error else {
        panic!("expected an environment error");
    };
    assert_eq!(
        source,
        EnvError::Bool {
            name: "FLAG".to_owned()
        }
    );
}

#[test]
fn rejects_unrelated_keys() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let error = loader
        .load("litellm_settings: {cohere_unknown: true}")
        .unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { .. }));
}

#[rstest]
#[case::temperature("temperature", "true")]
#[case::max_tokens("max_tokens", "true")]
#[case::presence_penalty("presence_penalty", "[0.5]")]
#[case::frequency_penalty("frequency_penalty", "[0.25]")]
#[case::seed_flag("seed", "true")]
#[case::seed_fraction("seed", "1.5")]
#[case::templates("custom_prompt_dict", "[]")]
fn rejects_malformed_deployment_values(#[case] key: &str, #[case] value: &str) {
    let source = format!(
        "model_list:
- model_name: first
  litellm_params: {{model: bedrock/unit}}
- model_name: second
  litellm_params: {{model: bedrock/unit, {key}: {value}}}
"
    );
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let error = loader.load(&source).unwrap_err();
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("expected an invalid scalar for {key}, got {error:?}");
    };
    assert_eq!(path, format!("model_list.1.litellm_params.{key}"));
}

#[test]
fn malformed_global_documents_name_the_setting() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let error = loader
        .load("litellm_settings: {documents: {text: invalid}}")
        .unwrap_err();
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("expected an invalid documents list, got {error:?}");
    };
    assert_eq!(path, "litellm_settings.documents");
}
