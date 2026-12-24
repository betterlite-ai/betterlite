#![cfg(test)]

mod support;

use std::time::Duration;

use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::ClientError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::call::prepare;
use super::error::{InteractionGetError, failure};
use super::{aget, get};
use crate::api::interactions::utils::selection::InteractionsProvider;
use support::{
    Call, Config, FixtureError, GET_BODY, Harness, base, environment_headers, environment_key,
    environment_params, number, pair_of_fixtures, request_key, request_of, request_params,
    response_of, text,
};

#[test]
fn get_defaults_to_gemini_when_no_provider_is_named() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").kwarg("api_base", text(&base(serving.address)));
    let answer = get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(answer.id.as_deref(), Some("int_1"));
    assert_eq!(answer.model.as_deref(), Some("gemini-2.5-flash"));
    assert_eq!(harness.state.custom_llm_provider.as_deref(), Some("gemini"));
    assert_eq!(
        environment_params(&config).get("custom_llm_provider"),
        Some(&JsonValue::Text("gemini".to_owned()))
    );
    assert_eq!(
        serving.finish().unwrap().line,
        "GET /v1beta/interactions/int_1 HTTP/1.1"
    );
}

#[rstest]
#[case::gemini("gemini", false)]
#[case::vertex("vertex_ai", true)]
#[case::vertex_beta("vertex_ai_beta", true)]
fn get_accepts_every_provider_with_an_interactions_config(
    #[case] provider: &str,
    #[case] vertex: bool,
) {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, studio, vertex_fixture) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1")
        .provider(provider)
        .kwarg("api_base", text(&base(serving.address)));
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(harness.state.custom_llm_provider.as_deref(), Some(provider));
    let used = if vertex { &vertex_fixture } else { &studio };
    assert_eq!(
        environment_params(used.as_ref()).get("custom_llm_provider"),
        Some(&JsonValue::Text(provider.to_owned()))
    );
    drop(serving.finish().unwrap().head);
}

#[rstest]
#[case::gemini("gemini", ProviderId::Gemini, InteractionsProvider::GoogleAiStudio)]
#[case::vertex("vertex_ai", ProviderId::VertexAi, InteractionsProvider::VertexAi)]
#[case::vertex_beta(
    "vertex_ai_beta",
    ProviderId::VertexAiBeta,
    InteractionsProvider::VertexAi
)]
fn prepare_keys_each_provider_with_its_own_client(
    #[case] provider: &str,
    #[case] expected: ProviderId,
    #[case] expected_kind: InteractionsProvider,
) {
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider(provider);
    let prepared = prepare::<FixtureError>(&call.request(), &mut harness.state, &harness.redactor)
        .expect("the provider has an interactions config");
    assert_eq!(prepared.kind, expected_kind);
    assert_eq!(prepared.client, expected);
}

#[test]
fn prepare_keys_vertex_ai_with_its_own_client() {
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("vertex_ai");
    let prepared = prepare::<FixtureError>(&call.request(), &mut harness.state, &harness.redactor)
        .expect("the provider has an interactions config");
    assert_eq!(prepared.kind, InteractionsProvider::VertexAi);
    assert_eq!(prepared.client, ProviderId::VertexAi);
}

#[test]
fn prepare_keys_vertex_ai_beta_with_its_own_client() {
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("vertex_ai_beta");
    let prepared = prepare::<FixtureError>(&call.request(), &mut harness.state, &harness.redactor)
        .expect("the provider has an interactions config");
    assert_eq!(prepared.kind, InteractionsProvider::VertexAi);
    assert_eq!(prepared.client, ProviderId::VertexAiBeta);
}

#[test]
fn get_takes_the_provider_from_the_kwargs() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("custom_llm_provider", text("vertex_ai"));
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(
        harness.state.custom_llm_provider.as_deref(),
        Some("vertex_ai")
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_prefers_the_argument_provider_over_the_kwargs() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1")
        .provider("gemini")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("custom_llm_provider", text("vertex_ai"));
    get(&configs, harness.deps(), &call.request()).expect("the argument provider is gemini");
    assert_eq!(harness.state.custom_llm_provider.as_deref(), Some("gemini"));
    drop(serving.finish().unwrap().head);
}

#[test]
fn a_null_kwargs_provider_keeps_the_null_in_the_parameters() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("custom_llm_provider", Json::Null);
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(harness.state.custom_llm_provider.as_deref(), Some("gemini"));
    assert_eq!(
        environment_params(&config).get("custom_llm_provider"),
        Some(&JsonValue::Null)
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_reports_an_unsupported_provider_as_a_bad_request() {
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("openai");
    let error = get(&configs, harness.deps(), &call.request()).expect_err("openai is unsupported");
    assert_eq!(
        error.error.to_string(),
        "Interactions API not supported for: openai"
    );
    assert!(matches!(
        &error.error,
        InteractionGetError::Unsupported { provider } if provider.as_str() == "openai"
    ));
    let ErrorClass::BadRequest(details) = &error.class else {
        panic!("expected a bad request, got {:?}", error.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("openai"));
    assert_eq!(
        details.message,
        "Interactions API not supported for: openai"
    );
}

#[test]
fn an_explicit_empty_provider_is_used_as_given() {
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("");
    let error = get(&configs, harness.deps(), &call.request()).expect_err("no provider is named");
    assert_eq!(
        error.error.to_string(),
        "Interactions API not supported for: "
    );
}

#[test]
fn get_reports_a_non_string_provider_as_a_bad_request_naming_the_field() {
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").kwarg("custom_llm_provider", number(5));
    let error =
        get(&configs, harness.deps(), &call.request()).expect_err("a number is no provider");
    let ErrorClass::BadRequest(details) = &error.class else {
        panic!("expected a bad request, got {:?}", error.class);
    };
    assert_eq!(details.body_param.as_deref(), Some("custom_llm_provider"));
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.status.0, 400);
}

#[test]
fn get_leaves_the_logging_object_alone_for_an_unsupported_provider() {
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("openai");
    get(&configs, harness.deps(), &call.request()).expect_err("openai is unsupported");
    assert!(harness.state.optional_params.is_empty());
    assert!(
        !harness
            .state
            .model_call_details
            .contains_key("interaction_id")
    );
    assert_eq!(harness.state.custom_llm_provider, None);
}

#[test]
fn get_records_the_interaction_id_and_the_call_id_before_the_request() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_7")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("litellm_call_id", text("call-42"));
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(harness.state.model, "");
    assert_eq!(harness.state.optional_params.len(), 1);
    assert_eq!(
        harness.state.optional_params.get("interaction_id"),
        Some(&text("int_7"))
    );
    assert_eq!(
        harness.state.model_call_details.get("interaction_id"),
        Some(&text("int_7"))
    );
    assert_eq!(
        harness.state.litellm_params.get("litellm_call_id"),
        Some(&text("call-42"))
    );
    assert_eq!(
        harness.state.model_call_details.get("custom_llm_provider"),
        Some(&text("gemini"))
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_records_a_null_call_id_when_the_caller_names_none() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_7").kwarg("api_base", text(&base(serving.address)));
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(
        harness.state.litellm_params.get("litellm_call_id"),
        Some(&Json::Null)
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_records_the_caller_metadata_on_the_logging_state() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let metadata = Json::Object(IndexMap::from([("user_api_key".to_owned(), text("k"))]));
    let litellm_metadata = Json::Object(IndexMap::from([(
        "tags".to_owned(),
        Json::List(vec![text("t")]),
    )]));
    let call = Call::new("int_1")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("metadata", metadata.clone())
        .kwarg("litellm_metadata", litellm_metadata.clone());
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(
        harness.state.litellm_params.get("metadata"),
        Some(&metadata)
    );
    assert_eq!(
        harness.state.litellm_params.get("litellm_metadata"),
        Some(&litellm_metadata)
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_drops_the_async_flag_from_the_transport_parameters() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("aget_interaction", Json::Bool(true))
        .kwarg("api_version", text("v1"));
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    let params = environment_params(&config);
    assert!(!params.contains_key("aget_interaction"));
    assert_eq!(
        params.get("api_version"),
        Some(&JsonValue::Text("v1".to_owned()))
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_forwards_the_extra_headers_and_the_interaction_id_to_the_provider() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_9")
        .header("x-extra", "yes")
        .kwarg("api_base", text(&base(serving.address)));
    get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(
        environment_headers(&config),
        vec![("x-extra".to_owned(), "yes".to_owned())]
    );
    let (interaction_id, _headers) = request_of(&config);
    assert_eq!(interaction_id, "int_9");
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_returns_the_transformed_response_and_records_the_pre_call() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").kwarg("api_base", text(&base(serving.address)));
    let answer = get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(answer.id.as_deref(), Some("int_1"));
    let (status, input) = response_of(&config);
    assert_eq!(status, 200);
    assert_eq!(input, "int_1");
    let pre_call = harness
        .record
        .pre_call
        .as_ref()
        .expect("the pre call is recorded");
    assert_eq!(pre_call.input, "int_1");
    assert_eq!(pre_call.api_key.expose_secret(), "");
    assert_eq!(
        pre_call.api_base,
        format!("{}/v1beta/interactions/int_1", base(serving.address))
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_maps_a_provider_status_to_its_error_class() {
    let serving = serve(
        reply(
            "404 fixture",
            &[],
            r#"{"error": {"message": "no such interaction"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").kwarg("api_base", text(&base(serving.address)));
    let error = get(&configs, harness.deps(), &call.request()).expect_err("the fixture refuses");
    assert!(matches!(&error.error, InteractionGetError::Provider(_)));
    let ErrorClass::NotFound(details) = &error.class else {
        panic!("expected a not found error, got {:?}", error.class);
    };
    assert_eq!(details.status.0, 404);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("gemini"));
    assert_eq!(
        harness.state.optional_params.get("interaction_id"),
        Some(&text("int_1"))
    );
    assert_eq!(
        harness.state.model_call_details.get("custom_llm_provider"),
        Some(&text("gemini"))
    );
    drop(serving.finish().unwrap().head);
}

#[test]
fn get_reports_a_request_that_cannot_be_built_as_an_api_connection_error() {
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1");
    let error = get(&configs, harness.deps(), &call.request()).expect_err("the url is relative");
    let ErrorClass::ApiConnection(context) = &error.class else {
        panic!("expected an api connection error, got {:?}", error.class);
    };
    assert_eq!(context.provider.as_deref(), Some("gemini"));
    assert!(context.message.contains("request URL is not valid"));
}

#[tokio::test]
async fn aget_answers_through_the_async_transport() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").kwarg("api_base", text(&base(serving.address)));
    let answer = aget(&configs, harness.deps(), &call.request())
        .await
        .expect("the fixture answers");
    assert_eq!(answer.id.as_deref(), Some("int_1"));
    assert_eq!(harness.state.custom_llm_provider.as_deref(), Some("gemini"));
    assert_eq!(
        serving.finish().unwrap().line,
        "GET /v1beta/interactions/int_1 HTTP/1.1"
    );
}

#[tokio::test]
async fn aget_carries_the_call_context_into_the_async_path() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_5")
        .header("x-extra", "yes")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("litellm_call_id", text("call-5"));
    aget(&configs, harness.deps(), &call.request())
        .await
        .expect("the fixture answers");
    assert_eq!(
        harness.state.optional_params.get("interaction_id"),
        Some(&text("int_5"))
    );
    assert_eq!(
        harness.state.litellm_params.get("litellm_call_id"),
        Some(&text("call-5"))
    );
    assert_eq!(response_of(&config).1, "int_5");
    let pre_call = harness
        .record
        .pre_call
        .as_ref()
        .expect("the pre call is recorded");
    assert_eq!(pre_call.input, "int_5");
    assert_eq!(
        environment_headers(&config),
        vec![("x-extra".to_owned(), "yes".to_owned())]
    );
    drop(serving.finish().unwrap().head);
}

#[tokio::test]
async fn aget_records_the_caller_metadata_on_the_logging_state() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let metadata = Json::Object(IndexMap::from([("user_api_key".to_owned(), text("k"))]));
    let call = Call::new("int_2")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("metadata", metadata.clone());
    aget(&configs, harness.deps(), &call.request())
        .await
        .expect("the fixture answers");
    assert_eq!(
        harness.state.litellm_params.get("metadata"),
        Some(&metadata)
    );
    drop(serving.finish().unwrap().head);
}

#[tokio::test]
async fn aget_reports_an_unsupported_provider_as_a_bad_request() {
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("openai");
    let error = aget(&configs, harness.deps(), &call.request())
        .await
        .expect_err("openai is unsupported");
    assert_eq!(
        error.error.to_string(),
        "Interactions API not supported for: openai"
    );
    let ErrorClass::BadRequest(details) = &error.class else {
        panic!("expected a bad request, got {:?}", error.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("openai"));
}

#[test]
fn get_reports_an_unknown_provider_as_a_bad_request() {
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("nope");
    let error = get(&configs, harness.deps(), &call.request()).expect_err("nope is no provider");
    let ErrorClass::BadRequest(details) = &error.class else {
        panic!("expected a bad request, got {:?}", error.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("nope"));
    assert_eq!(details.message, "Interactions API not supported for: nope");
}

#[test]
fn get_maps_a_client_unknown_provider_to_a_bad_request() {
    let harness = Harness::new();
    let fault = InteractionGetError::Client(Box::new(ClientError::UnknownProvider {
        provider: "nope".to_owned(),
    }));
    let failed = failure::<FixtureError>(fault, Some("nope"), &harness.redactor);
    let ErrorClass::BadRequest(details) = &failed.class else {
        panic!("expected a bad request, got {:?}", failed.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("nope"));
    assert_eq!(
        details.message,
        "\"nope\" is not a provider betterlite knows"
    );
}

#[tokio::test]
async fn aget_reports_a_provider_status_to_its_error_class() {
    let serving = serve(
        reply("500 fixture", &[], r#"{"error": {"message": "broken"}}"#),
        Duration::ZERO,
    )
    .unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").kwarg("api_base", text(&base(serving.address)));
    let error = aget(&configs, harness.deps(), &call.request())
        .await
        .expect_err("the fixture refuses");
    let ErrorClass::InternalServer(context) = &error.class else {
        panic!("expected an internal server error, got {:?}", error.class);
    };
    assert_eq!(context.provider.as_deref(), Some("gemini"));
    assert_eq!(
        harness.state.optional_params.get("interaction_id"),
        Some(&text("int_1"))
    );
    assert_eq!(
        harness.state.model_call_details.get("custom_llm_provider"),
        Some(&text("gemini"))
    );
    drop(serving.finish().unwrap().head);
}

fn assert_typed_key_get(config: &Config, harness: &Harness) {
    assert_eq!(environment_key(config).as_deref(), Some("kwarg-secret"));
    assert_eq!(request_key(config).as_deref(), Some("kwarg-secret"));
    for params in [environment_params(config), request_params(config)] {
        assert!(params.contains_key("api_base"));
        assert!(!params.contains_key("api_key"));
        assert!(
            !serde_json::to_string(&params)
                .unwrap()
                .contains("kwarg-secret")
        );
    }
    let pre_call = harness
        .record
        .pre_call
        .as_ref()
        .expect("the pre call is recorded");
    assert_eq!(pre_call.api_key.expose_secret(), "");
}

#[test]
fn typed_key_get_hands_the_kwargs_key_over_in_the_typed_field() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("api_key", text("kwarg-secret"));

    let answer = get(&configs, harness.deps(), &call.request()).expect("the fixture answers");

    assert_eq!(answer.id.as_deref(), Some("int_1"));
    assert_typed_key_get(&config, &harness);
    assert_eq!(
        serving.finish().unwrap().line,
        "GET /v1beta/interactions/int_1 HTTP/1.1"
    );
}

#[tokio::test]
async fn typed_key_aget_hands_the_kwargs_key_over_in_the_typed_field() {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1")
        .kwarg("api_base", text(&base(serving.address)))
        .kwarg("api_key", text("kwarg-secret"));

    let answer = aget(&configs, harness.deps(), &call.request())
        .await
        .expect("the fixture answers");

    assert_eq!(answer.id.as_deref(), Some("int_1"));
    assert_typed_key_get(&config, &harness);
    assert_eq!(
        serving.finish().unwrap().line,
        "GET /v1beta/interactions/int_1 HTTP/1.1"
    );
}

#[test]
fn typed_key_get_refuses_a_non_string_kwargs_api_key() {
    let (configs, config, _) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").kwarg("api_key", number(7));

    let error = get(&configs, harness.deps(), &call.request()).expect_err("a number is no API key");

    let ErrorClass::BadRequest(details) = &error.class else {
        panic!("expected a bad request, got {:?}", error.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("gemini"));
    assert_eq!(details.message, "litellm_params.api_key must be a string");
    assert_eq!(details.body_param.as_deref(), Some("api_key"));
    assert!(config.calls().is_empty());
    assert!(harness.record.pre_call.is_none());
    assert!(harness.state.optional_params.is_empty());
}

fn assert_pair_choice(used: &Config, unused: &Config, provider: &str) {
    assert_eq!(
        environment_params(used).get("custom_llm_provider"),
        Some(&JsonValue::Text(provider.to_owned()))
    );
    let (interaction_id, _) = request_of(used);
    assert_eq!(interaction_id, "int_1");
    let (status, _) = response_of(used);
    assert_eq!(status, 200_u16);
    assert!(unused.calls().is_empty());
}

#[rstest]
#[case::gemini(Some("gemini"), false)]
#[case::vertex(Some("vertex_ai"), true)]
#[case::vertex_beta(Some("vertex_ai_beta"), true)]
#[case::default(None, false)]
fn config_pair_get_picks_the_config_of_the_resolved_provider(
    #[case] provider: Option<&str>,
    #[case] vertex: bool,
) {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, studio, vertex_fixture) = pair_of_fixtures();
    let mut harness = Harness::new();
    let mut call = Call::new("int_1").kwarg("api_base", text(&base(serving.address)));
    if let Some(named) = provider {
        call = call.provider(named);
    }
    let answer = get(&configs, harness.deps(), &call.request()).expect("the fixture answers");
    assert_eq!(answer.id.as_deref(), Some("int_1"));
    let (used, unused) = if vertex {
        (&vertex_fixture, &studio)
    } else {
        (&studio, &vertex_fixture)
    };
    assert_pair_choice(used.as_ref(), unused.as_ref(), provider.unwrap_or("gemini"));
    drop(serving.finish().unwrap().head);
}

#[rstest]
#[case::gemini(Some("gemini"), false)]
#[case::vertex(Some("vertex_ai"), true)]
#[case::vertex_beta(Some("vertex_ai_beta"), true)]
#[case::default(None, false)]
#[tokio::test]
async fn config_pair_aget_picks_the_config_of_the_resolved_provider(
    #[case] provider: Option<&str>,
    #[case] vertex: bool,
) {
    let serving = serve(reply("200 fixture", &[], GET_BODY), Duration::ZERO).unwrap();
    let (configs, studio, vertex_fixture) = pair_of_fixtures();
    let mut harness = Harness::new();
    let mut call = Call::new("int_1").kwarg("api_base", text(&base(serving.address)));
    if let Some(named) = provider {
        call = call.provider(named);
    }
    let answer = aget(&configs, harness.deps(), &call.request())
        .await
        .expect("the fixture answers");
    assert_eq!(answer.id.as_deref(), Some("int_1"));
    let (used, unused) = if vertex {
        (&vertex_fixture, &studio)
    } else {
        (&studio, &vertex_fixture)
    };
    assert_pair_choice(used.as_ref(), unused.as_ref(), provider.unwrap_or("gemini"));
    drop(serving.finish().unwrap().head);
}

#[test]
fn config_pair_get_answers_unsupported_without_touching_either_config() {
    let (configs, studio, vertex) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("openai");
    let error = get(&configs, harness.deps(), &call.request()).expect_err("openai is unsupported");
    assert!(matches!(
        &error.error,
        InteractionGetError::Unsupported { provider } if provider.as_str() == "openai"
    ));
    assert!(studio.calls().is_empty());
    assert!(vertex.calls().is_empty());
}

#[tokio::test]
async fn config_pair_aget_answers_unsupported_without_touching_either_config() {
    let (configs, studio, vertex) = pair_of_fixtures();
    let mut harness = Harness::new();
    let call = Call::new("int_1").provider("openai");
    let error = aget(&configs, harness.deps(), &call.request())
        .await
        .expect_err("openai is unsupported");
    assert!(matches!(
        &error.error,
        InteractionGetError::Unsupported { provider } if provider.as_str() == "openai"
    ));
    assert!(studio.calls().is_empty());
    assert!(vertex.calls().is_empty());
}
