use std::time::Duration;

use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::{ClientError, Logging};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_test_ports::refused_port::RefusedPort;
use indexmap::IndexMap;
use serde_json::Number;

use crate::api::interactions::lifecycle::delete;
use crate::api::interactions::lifecycle::error::{InteractionLifecycleError, failure};

use super::support::{
    Call, FixtureError, assert_neither_config_used, assert_only_config_used,
    assert_typed_key_handed_over, base, deps, pair_of_fixtures, redactor, state, text,
};

#[test]
fn delete_reaches_the_provider_config_and_answers_with_its_result() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let call = Call::new("int-7")
        .header("x-extra", "yes")
        .kwarg("litellm_call_id", text("call-9"))
        .at(serving.address);
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let result = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    assert_eq!(result.id.as_deref(), Some("int-7"));
    assert!(result.success);
    assert_eq!(
        logging.optional_params.get("interaction_id"),
        Some(&text("int-7"))
    );
    assert_eq!(
        logging.litellm_params.get("litellm_call_id"),
        Some(&text("call-9"))
    );
    assert_eq!(logging.model, "gemini-2.5-flash");
    assert_eq!(logging.call_type, "generated");
    let received = serving.finish().unwrap();
    assert_eq!(received.line, "DELETE /v1beta/interactions/int-7 HTTP/1.1");
    assert_eq!(received.body, "");
    assert!(received.head.to_lowercase().contains("x-extra: yes"));
    assert_eq!(config.params().get("custom_llm_provider"), None);
}

#[test]
fn delete_keeps_the_callers_logging_details_and_records_its_pre_call() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let call = Call::new("int-4").at(serving.address);
    let details = JsonValue::Object(IndexMap::from([(
        "model".to_owned(),
        JsonValue::Text("gemini-2.5-flash".to_owned()),
    )]));
    let mut http = Logging::default();
    http.model_call_details
        .insert("litellm_params".to_owned(), details.clone());
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    let pre_call = http
        .pre_call
        .as_ref()
        .expect("the handler records its pre-call");
    assert_eq!(pre_call.input, "int-4");
    assert_eq!(
        pre_call.api_base,
        format!("{}/v1beta/interactions/int-4", base(serving.address))
    );
    assert_eq!(
        http.model_call_details.get("litellm_params"),
        Some(&details)
    );
    drop(serving.finish().unwrap());
}

#[test]
fn delete_carries_every_json_shape_into_the_handler_parameters() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let object = IndexMap::from([("flag".to_owned(), Json::Bool(true))]);
    let call = Call::new("int-1")
        .at(serving.address)
        .kwarg("nothing", Json::Null)
        .kwarg("count", Json::Number(Number::from(3_i32)))
        .kwarg("names", Json::List(vec![Json::Text("a".to_owned())]))
        .kwarg("object", Json::Object(object));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    let params = config.params();
    assert_eq!(params.get("nothing"), Some(&JsonValue::Null));
    assert_eq!(
        params.get("count"),
        Some(&JsonValue::Number(Number::from(3_i32)))
    );
    assert_eq!(
        params.get("names"),
        Some(&JsonValue::Array(vec![JsonValue::Text("a".to_owned())]))
    );
    assert_eq!(
        params.get("object"),
        Some(&JsonValue::Object(IndexMap::from([(
            "flag".to_owned(),
            JsonValue::Bool(true)
        )])))
    );
    drop(serving.finish().unwrap());
}

#[test]
fn delete_logs_the_metadata_the_caller_sent() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let metadata = IndexMap::from([("user_api_key".to_owned(), text("k"))]);
    let call = Call::new("int-1")
        .at(serving.address)
        .kwarg("metadata", Json::Object(metadata.clone()));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    assert_eq!(
        logging.litellm_params.get("metadata"),
        Some(&Json::Object(metadata))
    );
    drop(serving.finish().unwrap());
}

#[rstest::rstest]
#[case::absent(None, "gemini")]
#[case::empty(Some(""), "gemini")]
#[case::named(Some("vertex_ai"), "vertex_ai")]
fn delete_resolves_the_provider(#[case] provider: Option<&str>, #[case] expected: &str) {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let mut call = Call::new("int-1").at(serving.address);
    if let Some(named) = provider {
        call = call.provider(named);
    }
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    assert_eq!(logging.custom_llm_provider.as_deref(), Some(expected));
    assert_eq!(
        logging.model_call_details.get("custom_llm_provider"),
        Some(&text(expected))
    );
    drop(serving.finish().unwrap());
}

#[test]
fn delete_rejects_a_provider_without_an_interactions_api_as_a_bad_request() {
    let (configs, _, _) = pair_of_fixtures();
    let call = Call::new("int-1").provider("openai");
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let failed = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("openai has no interactions API");
    assert_eq!(
        failed.error.to_string(),
        "Interactions API not supported for: openai"
    );
    let ErrorClass::BadRequest(details) = &failed.class else {
        panic!("expected a bad request, got {:?}", failed.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("openai"));
    assert_eq!(
        details.message,
        "Interactions API not supported for: openai"
    );
    assert!(logging.optional_params.is_empty());
    assert!(logging.model_call_details.get("interaction_id").is_none());
}

#[test]
fn delete_maps_a_client_unknown_provider_to_a_bad_request() {
    let fault: InteractionLifecycleError<FixtureError> =
        InteractionLifecycleError::Client(Box::new(ClientError::UnknownProvider {
            provider: "nope".to_owned(),
        }));
    let failed = failure(fault, "nope", &redactor());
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

#[test]
fn delete_withdraws_the_async_flag_before_the_parameters_are_built() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let call = Call::new("int-1")
        .at(serving.address)
        .kwarg("adelete_interaction", Json::Bool(true))
        .kwarg("acancel_interaction", Json::Bool(true));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    let params = config.params();
    assert_eq!(params.get("adelete_interaction"), None);
    assert_eq!(
        params.get("acancel_interaction"),
        Some(&JsonValue::Bool(true))
    );
    drop(serving.finish().unwrap());
}

#[test]
fn delete_wraps_a_provider_error_with_its_status() {
    let serving = serve(
        reply("404 fixture", &[], "no such interaction"),
        Duration::ZERO,
    )
    .unwrap();
    let (configs, _, _) = pair_of_fixtures();
    let call = Call::new("int-1").at(serving.address);
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let failed = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("a 404 fails the deletion");
    let InteractionLifecycleError::Provider(error) = &failed.error else {
        panic!("expected the provider's own error, got {:?}", failed.error);
    };
    assert_eq!(error.status, 404);
    assert_eq!(error.message, "no such interaction");
    assert!(matches!(failed.class, ErrorClass::NotFound(_)));
    drop(serving.finish().unwrap());
}

#[test]
fn delete_rejects_a_fallback_timeout_it_cannot_turn_into_a_duration() {
    let (configs, _, _) = pair_of_fixtures();
    let call = Call::new("int-1").seconds(f64::NAN);
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let failed = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("NaN is not a duration");
    assert!(matches!(
        failed.error,
        InteractionLifecycleError::Timeout { .. }
    ));
    assert!(matches!(failed.class, ErrorClass::ApiConnection(_)));
    assert_eq!(
        logging.optional_params.get("interaction_id"),
        Some(&text("int-1"))
    );
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let bounded = Call::new("int-1")
        .at(serving.address)
        .seconds(f64::NAN)
        .timeout(Duration::from_secs(5));
    delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &bounded.request(),
    )
    .expect("the explicit timeout is usable");
    drop(serving.finish().unwrap());
}

#[test]
fn delete_rejects_a_litellm_parameter_outside_its_type() {
    let (configs, _, _) = pair_of_fixtures();
    let call = Call::new("int-1").kwarg("ssl_verify", text("yes"));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let failed = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("ssl_verify must be a boolean");
    let ErrorClass::BadRequest(details) = &failed.class else {
        panic!("expected a bad request, got {:?}", failed.class);
    };
    assert_eq!(details.body_param.as_deref(), Some("ssl_verify"));
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("gemini"));
    assert_eq!(details.status.0, 400);
}

#[test]
fn delete_reports_a_transport_failure_through_the_value_error_class() {
    let refused = RefusedPort::bind().expect("a refused port");
    let (configs, _, _) = pair_of_fixtures();
    let call = Call::new("int-1").at(refused.address);
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let failed = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("nothing listens on that port");
    assert!(matches!(
        failed.error,
        InteractionLifecycleError::Transport(_)
    ));
    assert!(matches!(failed.class, ErrorClass::ApiConnection(_)));
}

#[test]
fn typed_key_delete_hands_the_kwargs_key_over_in_the_typed_field() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, config, _) = pair_of_fixtures();
    let call = Call::new("int-1")
        .at(serving.address)
        .kwarg("api_key", text("kwarg-secret"));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();

    let result = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");

    assert_eq!(result.id.as_deref(), Some("int-1"));
    assert_typed_key_handed_over(&config, &http);
    let received = serving.finish().unwrap();
    assert_eq!(received.line, "DELETE /v1beta/interactions/int-1 HTTP/1.1");
    assert_eq!(received.body, "");
    assert!(!received.head.to_ascii_lowercase().contains("kwarg-secret"));
    assert!(!received.body.contains("kwarg-secret"));
}

#[test]
fn typed_key_delete_refuses_a_non_string_kwargs_api_key() {
    let refused = RefusedPort::bind().expect("a refused port");
    let (configs, config, _) = pair_of_fixtures();
    let call = Call::new("int-1")
        .at(refused.address)
        .kwarg("api_key", Json::Number(Number::from(7_i32)));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();

    let failed = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("a number is no API key");

    let ErrorClass::BadRequest(details) = &failed.class else {
        panic!("expected a bad request, got {:?}", failed.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("gemini"));
    assert_eq!(details.message, "litellm_params.api_key must be a string");
    assert_eq!(details.body_param.as_deref(), Some("api_key"));
    assert!(config.environments().is_empty());
    assert!(config.requests().is_empty());
    assert!(http.pre_call.is_none());
    assert!(logging.optional_params.is_empty());
}

#[rstest::rstest]
#[case::gemini(Some("gemini"), false)]
#[case::vertex_ai(Some("vertex_ai"), true)]
#[case::vertex_ai_beta(Some("vertex_ai_beta"), true)]
#[case::default(None, false)]
fn config_pair_delete_picks_the_config_of_the_resolved_provider(
    #[case] provider: Option<&str>,
    #[case] vertex: bool,
) {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let (configs, studio, vertex_config) = pair_of_fixtures();
    let mut call = Call::new("int-1").at(serving.address);
    if let Some(named) = provider {
        call = call.provider(named);
    }
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    drop(serving.finish().unwrap());
    let (used, unused) = if vertex {
        (&vertex_config, &studio)
    } else {
        (&studio, &vertex_config)
    };
    assert_only_config_used(used, unused);
}

#[test]
fn config_pair_delete_answers_unsupported_without_touching_either_config() {
    let (configs, studio, vertex) = pair_of_fixtures();
    let call = Call::new("int-1").provider("openai");
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let failed = delete(
        &configs,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("openai has no interactions API");
    assert_eq!(
        failed.error.to_string(),
        "Interactions API not supported for: openai"
    );
    assert!(matches!(failed.class, ErrorClass::BadRequest(_)));
    assert_neither_config_used(&studio, &vertex);
}
