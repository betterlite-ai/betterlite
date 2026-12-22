use std::error::Error as _;
use std::io::Error as IoError;
use std::sync::Arc;

use betterlite_core::api::interactions::streaming::error::{
    FieldTypeError, InteractionSourceError, InteractionStreamError,
};
use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_http::error::HttpError;
use betterlite_http::interactions::base::{ErrorClasses, Logging, Params, ResponseHeaders};
use betterlite_http::interactions::create::asynchronous::async_create_interaction;
use betterlite_http::interactions::get::asynchronous::async_get_interaction;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use indexmap::IndexMap;
use serde_json::Number;

use super::super::GoogleInteractionsConfig;
use super::super::error::GoogleInteractionError;
use super::support::{
    StreamHarness, assert_no_request, assert_provider_failure, assert_provider_status, clients,
    create_provider, create_request, fake_mint, get_provider, get_request, params_for, secret,
    serving, set_text, studio_config, vertex_config,
};
use crate::endpoint_target::error::EndpointTargetError;
use crate::model_urls::error::VertexUrlError;
use crate::studio_interactions::error::StudioInteractionError;
use crate::token_cache::error::CredentialCacheError;
use crate::vertex_interactions::error::VertexInteractionsError;

#[test]
fn failure_studio_value_errors_report_status_zero() {
    assert_provider_failure(
        &GoogleInteractionError::from(StudioInteractionError::MissingApiKey),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(StudioInteractionError::MissingTarget),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(StudioInteractionError::ImageConfigNotObject),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(StudioInteractionError::InteractionId(
            HttpError::DotSegment {
                field_name: "interaction_id".to_owned(),
            },
        )),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(StudioInteractionError::ResponseTooLarge {
            size: 10,
            limit: 5,
        }),
        0,
    );
}

#[test]
fn failure_vertex_value_errors_report_status_zero() {
    assert_provider_failure(
        &GoogleInteractionError::from(VertexInteractionsError::MissingProject),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(VertexInteractionsError::Mint(
            CredentialCacheError::MissingCredentials,
        )),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(VertexInteractionsError::Location(
            VertexUrlError::InvalidLocation,
        )),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(VertexInteractionsError::ApiBase(
            EndpointTargetError::BaseScheme,
        )),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::from(VertexInteractionsError::InteractionId(
            HttpError::DotSegment {
                field_name: "interaction_id".to_owned(),
            },
        )),
        0,
    );
}

#[test]
fn failure_other_error_kinds_report_status_zero() {
    let record = serde_json::from_str::<u8>("x").unwrap_err();
    let stream_source = InteractionStreamError::Source {
        source: InteractionSourceError::Body {
            source: HttpError::Timeout,
        },
    };
    assert_provider_failure(&GoogleInteractionError::BlockingInRuntime, 0);
    assert_provider_failure(&GoogleInteractionError::Record(record), 0);
    assert_provider_failure(
        &GoogleInteractionError::Runtime(IoError::other("runtime")),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::Stream(Box::new(InteractionStreamError::FieldType(
            FieldTypeError { field: "api_base" },
        ))),
        0,
    );
    assert_provider_failure(
        &GoogleInteractionError::Stream(Box::new(InteractionStreamError::Transform {
            source: GoogleInteractionError::BlockingInRuntime,
        })),
        0,
    );
    assert_provider_failure(&GoogleInteractionError::Stream(Box::new(stream_source)), 0);
}

#[test]
fn failure_error_sources_stay_attached() {
    let credentials = GoogleInteractionError::Credentials {
        field: "vertex_credentials",
        source: VertexTokenError {
            message: "unreadable credentials".to_owned(),
        },
    };
    let stream_field = GoogleInteractionError::Stream(Box::new(InteractionStreamError::FieldType(
        FieldTypeError { field: "api_base" },
    )));
    assert_provider_failure(&credentials, 0);
    assert!(
        credentials.source().is_some(),
        "credentials keep their cause"
    );
    assert_provider_failure(&stream_field, 0);
    assert!(
        stream_field.source().is_some(),
        "stream setup keeps its cause"
    );
}

#[test]
fn failure_params_error_reports_bad_request() {
    let error = GoogleInteractionError::Params { field: "stream" };
    assert_provider_failure(&error, 400);
    assert_eq!(
        error.to_string(),
        "the interaction parameter stream does not have the type the interactions API declares"
    );
}

#[test]
fn failure_gemini_error_reports_status_and_body() {
    let error = GoogleInteractionError::from(StudioInteractionError::Gemini {
        status: 429,
        body: "quota exceeded".to_owned(),
        headers: IndexMap::from([("x-goog-request".to_owned(), "r".to_owned())]),
    });
    assert_provider_status(&error, 429, "quota exceeded");
    assert_eq!(
        error.to_string(),
        "Gemini answered with status 429: quota exceeded"
    );
}

fn assert_error_class(config: &GoogleInteractionsConfig) {
    let headers = ResponseHeaders::from([("x-goog-request".to_owned(), "r".to_owned())]);
    let error = ErrorClasses::get_error_class(config, "rate limited", 429, &headers);
    assert_provider_status(&error, 429, "rate limited");
    assert_ne!(error.to_string(), "rate limited");
    let GoogleInteractionError::Status {
        status,
        message,
        headers: seen_headers,
    } = error
    else {
        panic!("get_error_class answers the Status error");
    };
    assert_eq!(status, 429);
    assert_eq!(message, "rate limited");
    assert_eq!(seen_headers, headers);
}

#[test]
fn failure_get_error_class_reports_status_for_both_providers() {
    let studio_harness = StreamHarness::new(IndexMap::new());
    let studio = studio_config(&studio_harness.handles);
    assert_error_class(&studio);
    let vertex_harness = StreamHarness::new(IndexMap::new());
    let vertex = vertex_config(fake_mint("token", "project"), &vertex_harness.handles);
    assert_error_class(&vertex);
}

#[tokio::test]
async fn failure_studio_missing_target_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(None, Some(&input), &optional, &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the missing target fails");
    };
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::MissingTarget)
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn failure_studio_image_config_not_object_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let generation =
        IndexMap::from([("image_config".to_owned(), JsonValue::Text("bad".to_owned()))]);
    let mut optional = Params::new();
    optional.insert(
        "generation_config".to_owned(),
        JsonValue::Object(generation),
    );
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the image config fails");
    };
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::ImageConfigNotObject)
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn failure_studio_get_without_key_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let request = get_request("int-1", &params);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_get_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the missing key fails");
    };
    let error = get_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::MissingApiKey)
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn failure_studio_invalid_interaction_id_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let key = secret("typed-key");
    let mut request = get_request(".", &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_get_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the dot id fails");
    };
    let error = get_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::InteractionId(_))
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn failure_studio_wrong_typed_param_reports_bad_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let mut optional = Params::new();
    set_text(&mut optional, "stream", "yes");
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the wrong type fails");
    };
    let error = create_provider(failure);
    assert_provider_failure(&error, 400);
    assert!(matches!(
        error,
        GoogleInteractionError::Params { field: "stream" }
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn failure_studio_create_non_json_reply_is_gemini_error() {
    let server = serving("200 OK", &[], "not json");
    let params = params_for(&server);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the non-JSON reply fails");
    };
    let error = create_provider(failure);
    assert_provider_status(&error, 200, "not json");
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::Gemini { .. })
    ));
    server.finish().expect("the fixture saw the request");
}

#[tokio::test]
async fn failure_studio_get_wrong_shape_reply_is_record_error() {
    let server = serving("200 OK", &[], "[]");
    let params = params_for(&server);
    let key = secret("typed-key");
    let mut request = get_request("int-1", &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_get_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the wrong shape fails");
    };
    let error = get_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::Record(_))
    ));
    server.finish().expect("the fixture saw the request");
}

#[tokio::test]
async fn failure_vertex_invalid_location_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let mut params = params_for(&server);
    set_text(&mut params, "vertex_location", "attacker.example/");
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(mint, &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.provider = ProviderId::VertexAi;
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the invalid location fails");
    };
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Vertex(VertexInteractionsError::Location(
            VertexUrlError::InvalidLocation
        ))
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn failure_vertex_invalid_interaction_id_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let mut request = get_request(".", &params);
    request.provider = ProviderId::VertexAi;
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_get_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the dot id fails");
    };
    let error = get_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Vertex(VertexInteractionsError::InteractionId(_))
    ));
    assert_eq!(mint.calls().len(), 1);
    assert_no_request(server);
}

#[tokio::test]
async fn failure_vertex_wrong_typed_param_reports_bad_request() {
    let server = serving("200 OK", &[], "{}");
    let mut params = params_for(&server);
    params.insert(
        "vertex_project".to_owned(),
        JsonValue::Number(Number::from(1_u64)),
    );
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let request = get_request("int-1", &params);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_get_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the wrong type fails");
    };
    let error = get_provider(failure);
    assert_provider_failure(&error, 400);
    assert!(matches!(
        error,
        GoogleInteractionError::Params {
            field: "vertex_project"
        }
    ));
    assert!(mint.calls().is_empty(), "the mint never ran");
    assert_no_request(server);
}

#[tokio::test]
async fn failure_transport_429_reports_status_and_headers() {
    let server = serving(
        "429 Too Many Requests",
        &[("x-goog-request", "r")],
        "quota exceeded",
    );
    let params = params_for(&server);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the 429 fails");
    };
    let error = create_provider(failure);
    assert_provider_status(&error, 429, "quota exceeded");
    let GoogleInteractionError::Status {
        status,
        message,
        headers,
    } = error
    else {
        panic!("a non-2xx create status is the Status error");
    };
    assert_eq!(status, 429);
    assert_eq!(message, "quota exceeded");
    assert_eq!(headers.get("x-goog-request").map(String::as_str), Some("r"));
    server.finish().expect("the fixture saw the request");
}
