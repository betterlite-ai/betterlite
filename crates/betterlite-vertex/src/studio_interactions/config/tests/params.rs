use std::error::Error as StdError;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use super::super::error::GoogleInteractionError;
use super::super::params::{InteractionParams, decision_json, interaction_options};
use super::support::{assert_provider_failure, parse, set_bool, set_text};
use crate::studio_interactions::request::InteractionOptions;

fn refused_parse(field: &'static str, value: JsonValue) -> GoogleInteractionError {
    let mut params = Params::new();
    params.insert(field.to_owned(), value);
    InteractionParams::parse(&params)
        .err()
        .expect("the wrong type fails")
}

fn refused_options(field: &'static str, value: JsonValue) -> GoogleInteractionError {
    let mut params = Params::new();
    params.insert(field.to_owned(), value);
    interaction_options(&params)
        .err()
        .expect("the wrong option fails")
}

#[test]
fn params_parse_reads_both_aliases() {
    let mut params = Params::new();
    set_text(&mut params, "vertex_project", "project");
    set_text(&mut params, "vertex_ai_project", "ai-project");
    set_text(&mut params, "vertex_location", "us-central1");
    set_text(&mut params, "vertex_ai_location", "us");
    set_text(&mut params, "vertex_credentials", "plain-key");
    set_text(&mut params, "vertex_ai_credentials", "ai-key");
    let parsed = InteractionParams::parse(&params).unwrap();
    let vertex = parsed.vertex();
    assert_eq!(vertex.project, Some("project"));
    assert_eq!(vertex.ai_project, Some("ai-project"));
    assert_eq!(vertex.location, Some("us-central1"));
    assert_eq!(vertex.ai_location, Some("us"));
    assert_eq!(
        vertex.credentials.and_then(ConfiguredCredentials::as_text),
        Some("plain-key")
    );
    assert_eq!(
        vertex
            .ai_credentials
            .and_then(ConfiguredCredentials::as_text),
        Some("ai-key")
    );
}

#[test]
fn params_parse_treats_absent_as_unset() {
    let parsed = InteractionParams::parse(&Params::new()).unwrap();
    let vertex = parsed.vertex();
    assert_eq!(
        (
            vertex.project,
            vertex.ai_project,
            vertex.location,
            vertex.ai_location
        ),
        (None, None, None, None)
    );
    assert!(vertex.credentials.is_none(), "credentials start unset");
    assert!(
        vertex.ai_credentials.is_none(),
        "alias credentials start unset"
    );
}

#[test]
fn params_parse_treats_null_as_unset() {
    let mut params = Params::new();
    params.insert("vertex_project".to_owned(), JsonValue::Null);
    params.insert("vertex_ai_project".to_owned(), JsonValue::Null);
    params.insert("vertex_location".to_owned(), JsonValue::Null);
    params.insert("vertex_ai_location".to_owned(), JsonValue::Null);
    params.insert("vertex_credentials".to_owned(), JsonValue::Null);
    params.insert("vertex_ai_credentials".to_owned(), JsonValue::Null);
    let parsed = InteractionParams::parse(&params).unwrap();
    let vertex = parsed.vertex();
    assert_eq!(
        (
            vertex.project,
            vertex.ai_project,
            vertex.location,
            vertex.ai_location
        ),
        (None, None, None, None)
    );
    assert!(vertex.credentials.is_none(), "null credentials are unset");
    assert!(vertex.ai_credentials.is_none(), "null aliases are unset");
}

#[rstest]
#[case::project("vertex_project", JsonValue::Bool(true))]
#[case::ai_project("vertex_ai_project", JsonValue::Number(Number::from(1_i64)))]
#[case::location("vertex_location", JsonValue::Array(Vec::new()))]
#[case::ai_location("vertex_ai_location", JsonValue::Object(IndexMap::new()))]
#[case::credentials("vertex_credentials", JsonValue::Bool(true))]
#[case::ai_credentials("vertex_ai_credentials", JsonValue::Number(Number::from(2_i64)))]
fn params_parse_refuses_wrong_types(#[case] field: &'static str, #[case] value: JsonValue) {
    let error = refused_parse(field, value);
    assert!(matches!(error, GoogleInteractionError::Params { field: failed } if failed == field));
}

#[rstest]
#[case::primary("vertex_credentials")]
#[case::alias("vertex_ai_credentials")]
fn params_parse_refuses_invalid_credentials_object(#[case] field: &'static str) {
    let mut params = Params::new();
    let document = JsonValue::Object(IndexMap::from([(
        "type".to_owned(),
        JsonValue::Text("unknown".to_owned()),
    )]));
    params.insert(field.to_owned(), document);
    let error = InteractionParams::parse(&params)
        .err()
        .expect("the invalid credential object fails");
    assert_provider_failure(&error, 0);
    assert!(matches!(
        &error,
        GoogleInteractionError::Credentials { field: failed, source }
            if *failed == field && !source.message.is_empty()
    ));
    assert!(
        StdError::source(&error).is_some(),
        "the credential error stays the source"
    );
}

#[test]
fn params_parse_accepts_a_structured_credentials_object() {
    let mut params = Params::new();
    let document = JsonValue::Object(IndexMap::from([
        (
            "type".to_owned(),
            JsonValue::Text("service_account".to_owned()),
        ),
        (
            "private_key".to_owned(),
            JsonValue::Text("secret".to_owned()),
        ),
        (
            "client_email".to_owned(),
            JsonValue::Text("a@example.test".to_owned()),
        ),
    ]));
    params.insert("vertex_credentials".to_owned(), document);
    let parsed = InteractionParams::parse(&params).unwrap();
    let vertex = parsed.vertex();
    assert!(
        vertex.credentials.is_some(),
        "the structured credentials parse"
    );
    assert_eq!(
        vertex.credentials.and_then(ConfiguredCredentials::as_text),
        None
    );
}

#[test]
fn params_options_start_empty() {
    let options = interaction_options(&Params::new()).unwrap();
    assert_eq!(options, InteractionOptions::default());
}

#[test]
fn params_options_treat_null_as_absent() {
    let mut params = Params::new();
    params.insert("tools".to_owned(), JsonValue::Null);
    params.insert("system_instruction".to_owned(), JsonValue::Null);
    params.insert("stream".to_owned(), JsonValue::Null);
    params.insert("store".to_owned(), JsonValue::Null);
    params.insert("background".to_owned(), JsonValue::Null);
    params.insert("environment".to_owned(), JsonValue::Null);
    params.insert("response_modalities".to_owned(), JsonValue::Null);
    params.insert("previous_interaction_id".to_owned(), JsonValue::Null);
    params.insert("response_format".to_owned(), JsonValue::Null);
    params.insert("response_mime_type".to_owned(), JsonValue::Null);
    params.insert("generation_config".to_owned(), JsonValue::Null);
    let options = interaction_options(&params).unwrap();
    assert_eq!(options, InteractionOptions::default());
}

#[test]
fn params_options_copy_structured_values() {
    let mut params = Params::new();
    let tools = JsonValue::Array(vec![JsonValue::Object(IndexMap::from([(
        "google_search".to_owned(),
        JsonValue::Object(IndexMap::new()),
    )]))]);
    params.insert("tools".to_owned(), tools);
    set_text(&mut params, "system_instruction", "be brief");
    params.insert(
        "environment".to_owned(),
        JsonValue::Text("linux".to_owned()),
    );
    let modalities = vec![
        JsonValue::Text("text".to_owned()),
        JsonValue::Text("image".to_owned()),
    ];
    params.insert(
        "response_modalities".to_owned(),
        JsonValue::Array(modalities),
    );
    let format = JsonValue::Object(IndexMap::from([(
        "type".to_owned(),
        JsonValue::Text("object".to_owned()),
    )]));
    params.insert("response_format".to_owned(), format);
    let options = interaction_options(&params).unwrap();
    assert_eq!(options.tools, Some(parse(r#"[{"google_search":{}}]"#)));
    assert_eq!(
        options.system_instruction,
        Some(Json::Text("be brief".to_owned()))
    );
    assert_eq!(options.environment, Some(Json::Text("linux".to_owned())));
    assert_eq!(
        options.response_modalities,
        Some(vec!["text".to_owned(), "image".to_owned()])
    );
    assert_eq!(options.response_format, Some(parse(r#"{"type":"object"}"#)));
}

#[test]
fn params_options_copy_scalar_values() {
    let mut params = Params::new();
    set_bool(&mut params, "stream", true);
    set_bool(&mut params, "store", false);
    set_bool(&mut params, "background", true);
    set_text(&mut params, "previous_interaction_id", "v1_p");
    set_text(&mut params, "response_mime_type", "application/json");
    let options = interaction_options(&params).unwrap();
    assert_eq!(
        (options.stream, options.store, options.background),
        (Some(true), Some(false), Some(true))
    );
    assert_eq!(options.previous_interaction_id.as_deref(), Some("v1_p"));
    assert_eq!(
        options.response_mime_type.as_deref(),
        Some("application/json")
    );
}

#[test]
fn params_options_ignore_agent_config() {
    let mut params = Params::new();
    params.insert("agent_config".to_owned(), JsonValue::Bool(true));
    params.insert("stream".to_owned(), JsonValue::Bool(false));
    let options = interaction_options(&params).unwrap();
    assert_eq!(options.stream, Some(false));
    assert_eq!(
        options,
        InteractionOptions {
            tools: None,
            system_instruction: None,
            stream: Some(false),
            store: None,
            background: None,
            environment: None,
            response_modalities: None,
            previous_interaction_id: None,
            response_format: None,
            response_mime_type: None,
            generation_config: None,
        }
    );
}

#[rstest]
#[case::stream_text("stream", JsonValue::Text("yes".to_owned()))]
#[case::stream_number("stream", JsonValue::Number(Number::from(1_i64)))]
#[case::stream_array("stream", JsonValue::Array(Vec::new()))]
#[case::stream_object("stream", JsonValue::Object(IndexMap::new()))]
#[case::store_number("store", JsonValue::Number(Number::from(1_i64)))]
#[case::background_number("background", JsonValue::Number(Number::from(1_i64)))]
fn params_options_refuse_wrong_bool(#[case] field: &'static str, #[case] value: JsonValue) {
    let error = refused_options(field, value);
    assert!(matches!(error, GoogleInteractionError::Params { field: failed } if failed == field));
}

#[rstest]
#[case::previous_number("previous_interaction_id", JsonValue::Number(Number::from(1_i64)))]
#[case::previous_bool("previous_interaction_id", JsonValue::Bool(true))]
#[case::mime_bool("response_mime_type", JsonValue::Bool(true))]
#[case::mime_array("response_mime_type", JsonValue::Array(Vec::new()))]
fn params_options_refuse_wrong_text(#[case] field: &'static str, #[case] value: JsonValue) {
    let error = refused_options(field, value);
    assert_eq!(
        error.to_string(),
        format!(
            "the interaction parameter {field} does not have the type the interactions API declares"
        )
    );
}

#[test]
fn params_modalities_accept_arrays_and_null() {
    let mut params = Params::new();
    params.insert("response_modalities".to_owned(), JsonValue::Null);
    assert_eq!(
        interaction_options(&params).unwrap().response_modalities,
        None
    );
    params.insert(
        "response_modalities".to_owned(),
        JsonValue::Array(Vec::new()),
    );
    assert_eq!(
        interaction_options(&params).unwrap().response_modalities,
        Some(Vec::new())
    );
    let modalities = vec![
        JsonValue::Text("text".to_owned()),
        JsonValue::Text("image".to_owned()),
    ];
    params.insert(
        "response_modalities".to_owned(),
        JsonValue::Array(modalities),
    );
    assert_eq!(
        interaction_options(&params).unwrap().response_modalities,
        Some(vec!["text".to_owned(), "image".to_owned()])
    );
}

#[rstest]
#[case::text(JsonValue::Text("text".to_owned()))]
#[case::bool(JsonValue::Bool(true))]
#[case::number(JsonValue::Number(Number::from(1_i64)))]
#[case::object(JsonValue::Object(IndexMap::new()))]
#[case::number_item(JsonValue::Array(vec![JsonValue::Number(Number::from(1_i64))]))]
#[case::mixed(JsonValue::Array(vec![
    JsonValue::Text("text".to_owned()),
    JsonValue::Bool(false),
]))]
fn params_modalities_refuse_other_shapes(#[case] value: JsonValue) {
    let error = refused_options("response_modalities", value);
    assert_eq!(
        error.to_string(),
        "the interaction parameter response_modalities does not have the type the interactions API declares"
    );
}

#[test]
fn params_generation_config_treats_unset_and_null_as_none() {
    let mut params = Params::new();
    assert_eq!(
        interaction_options(&params).unwrap().generation_config,
        None
    );
    params.insert("generation_config".to_owned(), JsonValue::Null);
    assert_eq!(
        interaction_options(&params).unwrap().generation_config,
        None
    );
}

#[test]
fn params_generation_config_accepts_objects() {
    let mut params = Params::new();
    params.insert(
        "generation_config".to_owned(),
        JsonValue::Object(IndexMap::new()),
    );
    assert_eq!(
        interaction_options(&params).unwrap().generation_config,
        Some(IndexMap::new())
    );
    let image_config = JsonValue::Object(IndexMap::from([(
        "aspect_ratio".to_owned(),
        JsonValue::Text("1:1".to_owned()),
    )]));
    let config = JsonValue::Object(IndexMap::from([
        (
            "temperature".to_owned(),
            JsonValue::Number(Number::from(1_i64)),
        ),
        ("image_config".to_owned(), image_config),
    ]));
    params.insert("generation_config".to_owned(), config);
    let parsed = interaction_options(&params)
        .unwrap()
        .generation_config
        .expect("the generation config parses");
    let expected = parse(r#"{"temperature":1,"image_config":{"aspect_ratio":"1:1"}}"#);
    let Json::Object(expected_fields) = expected else {
        panic!("the expected generation config is an object");
    };
    assert_eq!(parsed, expected_fields);
}

#[rstest]
#[case::bool(JsonValue::Bool(true))]
#[case::number(JsonValue::Number(Number::from(1_i64)))]
#[case::text(JsonValue::Text("x".to_owned()))]
#[case::array(JsonValue::Array(Vec::new()))]
fn params_generation_config_refuses_non_objects(#[case] value: JsonValue) {
    let error = refused_options("generation_config", value);
    assert_eq!(
        error.to_string(),
        "the interaction parameter generation_config does not have the type the interactions API declares"
    );
}

#[test]
fn params_decision_json_walks_every_kind() {
    let input = JsonValue::Object(IndexMap::from([
        ("none".to_owned(), JsonValue::Null),
        ("flag".to_owned(), JsonValue::Bool(true)),
        ("count".to_owned(), JsonValue::Number(Number::from(4_i64))),
        ("text".to_owned(), JsonValue::Text("word".to_owned())),
        (
            "list".to_owned(),
            JsonValue::Array(vec![
                JsonValue::Bool(false),
                JsonValue::Number(Number::from(2_i64)),
            ]),
        ),
        (
            "nested".to_owned(),
            JsonValue::Object(IndexMap::from([("inner".to_owned(), JsonValue::Null)])),
        ),
    ]));
    assert_eq!(
        decision_json(&input),
        parse(
            r#"{"none":null,"flag":true,"count":4,"text":"word","list":[false,2],"nested":{"inner":null}}"#
        )
    );
}
