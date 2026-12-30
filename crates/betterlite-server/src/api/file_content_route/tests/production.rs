use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_auth::auth_model_lists::providers::ProviderModels as _;
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_content_stream::error::FileContentError;
use betterlite_core::api::file_content_stream::target::{
    ContentLogger, ContentLogging as _, ContentMode, ContentOperation, ContentTarget,
    FileContentDispatch as _, GenericContent, NewLogger, StreamIdentity,
};
use betterlite_core::api::file_http_content::config::ContentParams;
use betterlite_core::api::fine_tuning_read::{ReadTimeout, ReadTimeoutValue};
use betterlite_core::api::resource_sdk_settings::timeout::{FineTuningTimeout, StructuredTimeout};
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::files::FilesApi;
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::files::records::FileContentRequest;
use betterlite_provider::api::file_provider_selection::FileProviderConfig;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::super::dispatch::{ContentDispatch, DispatchError, SilentLogging, deadline};
use super::super::flow::support::{NoProviders, pre_call_envelope};
use super::super::open::environment::environment_variables;
use super::super::open::{ProductionOpener, failure, integer, kwargs, stream, text, text_map};
use super::super::ports::{OpenCall, OpenFailure};
use super::support;
use crate::auth::entity_model_access::EntityModelRule;
use crate::pre_call::failure::PreCallFailure;
use crate::routes::tests::{snapshot_over, state_for};
use crate::state::entity_model_access::content::production_rule;

fn dispatch() -> ContentDispatch {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let state = state_for(&config);
    ContentDispatch {
        openai: FilesApi {
            transport: state.shared.client.clone(),
            boundaries: Uuid::new_v4,
        },
        client: state.shared.client.clone(),
        environment: BTreeMap::new(),
        config: Arc::new(config),
    }
}

#[tokio::test]
async fn studio_content_remains_unsupported() {
    let target = GenericContent {
        config: FileProviderConfig::GoogleAiStudio,
        params: ContentParams::default(),
        trusted: None,
        headers: BTreeMap::new(),
        logger: ContentLogger::Created(Box::new(NewLogger {
            call_type: "afile_content",
            start_time: Utc::now().fixed_offset(),
            litellm_call_id: "call".to_owned(),
            function_id: "content".to_owned(),
        })),
        client: None,
        mode: ContentMode {
            is_async: true,
            timeout: FineTuningTimeout::Seconds(10.0),
        },
    };
    let request = FileContentRequest {
        file_id: "files/f".to_owned(),
        extra_headers: IndexMap::new(),
        extra_body: IndexMap::new(),
        timeout: None,
    };
    let result = dispatch()
        .content(
            ContentTarget::Generic(Box::new(target)),
            ContentOperation::Buffered { request: &request },
        )
        .await;
    assert!(matches!(
        result,
        Err(DispatchError::Unbuilt {
            config: "GoogleAIStudioFilesHandler"
        })
    ));
}

#[tokio::test]
async fn production_grants_have_entity_sources() {
    let config = ConfigLoader { lookup: BTreeMap::new() }
        .load("general_settings:\n  database_url: postgresql://postgres:postgres@localhost:5432/content\n")
        .unwrap();
    let state = state_for(&config);
    let key = support::empty_key();
    let rule =
        production_rule::<support::Catalog>(&state, &key, &TaskTracker::new(), None).unwrap();
    assert!(rule.key.is_some());
    assert!(rule.teams.as_ref().unwrap().database.is_some());
    assert!(rule.projects.as_ref().unwrap().store.is_some());
    assert!(rule.member_checks.memberships.is_some());
    assert!((rule.now)() > 1.0_f64);
    assert_empty_entity_caches(&rule).await;
    let missing = state_for(
        &ConfigLoader {
            lookup: BTreeMap::new(),
        }
        .load("{}")
        .unwrap(),
    );
    let unconfigured =
        production_rule::<support::Catalog>(&missing, &key, &TaskTracker::new(), None).unwrap();
    assert!(unconfigured.projects.as_ref().unwrap().store.is_some());
}

async fn assert_empty_entity_caches(rule: &EntityModelRule) {
    let teams = rule.teams.as_ref().unwrap();
    let projects = rule.projects.as_ref().unwrap();
    let team = teams.cache.read_team("team").await.unwrap();
    let group = teams.cache.read_access_group("group").await.unwrap();
    let permission = teams.permission_cache.read("permission").await.unwrap();
    let organization = projects.cache.read_org("org", false).await.unwrap();
    let project = projects.cache.read_project("project").await.unwrap();
    assert!(team.is_none());
    assert!(group.is_none());
    assert!(permission.is_none());
    assert!(organization.is_none());
    assert!(project.is_none());
    assert_eq!(
        teams.permission_cache.management_ttl().to_bits(),
        0.0_f64.to_bits()
    );
    assert_eq!(projects.cache.management_ttl().to_bits(), 0.0_f64.to_bits());
}

#[test]
fn only_providers_with_a_files_config_reach_the_generic_target() {
    let dispatch = dispatch();
    assert!(dispatch.files_config(ProviderId::Gemini).is_some());
    assert!(dispatch.files_config(ProviderId::Openai).is_none());
}

#[test]
fn deadlines_read_seconds_and_the_first_structured_phase() {
    assert_eq!(
        deadline(FineTuningTimeout::Seconds(2.5_f64)),
        Some(Duration::try_from_secs_f64(2.5_f64).unwrap())
    );
    assert_eq!(deadline(FineTuningTimeout::Seconds(f64::NAN)), None);
    let read = StructuredTimeout {
        connect: None,
        read: Some(3.0_f64),
        write: None,
        pool: None,
    };
    assert_eq!(
        deadline(FineTuningTimeout::Structured(read)),
        Some(Duration::from_secs(3))
    );
    let connect = StructuredTimeout {
        connect: Some(1.5_f64),
        read: None,
        write: None,
        pool: None,
    };
    assert_eq!(
        deadline(FineTuningTimeout::Structured(connect)),
        Some(Duration::try_from_secs_f64(1.5_f64).unwrap())
    );
    let none = StructuredTimeout {
        connect: None,
        read: None,
        write: None,
        pool: None,
    };
    assert_eq!(
        deadline(FineTuningTimeout::Structured(none)),
        Some(Duration::from_secs(600))
    );
}

#[test]
fn the_silent_logger_records_nothing() {
    let logging = SilentLogging;
    logging.record_identity(&StreamIdentity {
        model: "m",
        custom_llm_provider: "openai",
        api_base: None,
    });
    let logger = Arc::new(SilentLogging).stream_logger();
    assert!(logger.start_time().is_none());
    assert!(logger.details_api_base().is_none());
    let start = Utc::now().fixed_offset();
    let end = Utc::now().fixed_offset();
    assert!(logger.build_payload(&Json::Null, start, end).is_none());
}

#[test]
fn kwargs_carry_the_fields_the_sdk_accepts() {
    let data = support::object(
        r#"{"api_key":"sk-up","api_base":"https://up.test/v1","api_version":"2024-01-01","organization":"org","max_retries":2,"litellm_call_id":"call-1","id":"file-id","timeout":30,"request_timeout":10}"#,
    );
    let kwargs = kwargs(&data, None).unwrap();
    assert!(kwargs.api_key.is_some());
    assert_eq!(kwargs.api_base.as_deref(), Some("https://up.test/v1"));
    assert_eq!(kwargs.api_version.as_deref(), Some("2024-01-01"));
    assert_eq!(kwargs.organization.as_deref(), Some("org"));
    assert_eq!(kwargs.max_retries, Some(2_i64));
    assert_eq!(kwargs.litellm_call_id.as_deref(), Some("call-1"));
    assert_eq!(kwargs.id.as_deref(), Some("file-id"));
    let Some(ReadTimeout::Plain(ReadTimeoutValue::Number(timeout))) = kwargs.timeout else {
        panic!("the numeric timeout decodes as a plain number");
    };
    assert_eq!(timeout.as_u64(), Some(30));
    let Some(ReadTimeoutValue::Number(request_timeout)) = kwargs.request_timeout else {
        panic!("the numeric request timeout decodes as a plain number");
    };
    assert_eq!(request_timeout.as_u64(), Some(10));
}

// the routed deployment's key rides in the trusted snapshot, so it wins over a key the request data carries
#[test]
fn a_trusted_key_precedes_the_data_key() {
    let data = support::object(r#"{"api_key":"sk-request"}"#);
    let mut values = BTreeMap::new();
    values.insert(
        String::from("api_key"),
        SecretString::from(String::from("sk-deployment")),
    );
    let trusted = TrustedCredentials { values };
    let kwargs = kwargs(&data, Some(&trusted)).unwrap();
    assert_eq!(
        kwargs.api_key.map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-deployment"))
    );
}

// a timeout of the wrong shape fails the call and names the field the body got wrong
#[test]
fn a_timeout_of_the_wrong_shape_names_the_field() {
    let data = support::object(r#"{"timeout":{"connect":"soon"}}"#);
    let error = kwargs(&data, None).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("timeout is not the type its field declares: "),
        "{error}"
    );
    let request = support::object(r#"{"request_timeout":["ten"]}"#);
    let request_error = kwargs(&request, None).unwrap_err();
    assert!(
        request_error
            .to_string()
            .starts_with("request_timeout is not the type its field declares: "),
        "{request_error}"
    );
}

// afile_content(**data): a rewrite the pre-call made wins over the route's own id, provider and stream
#[test]
fn the_processed_data_overrides_the_route_defaults() {
    let call = OpenCall {
        file_id: String::from("route-id"),
        provider: String::from("openai"),
        data: JsonObject::new(),
        stream: true,
        trusted: None,
    };
    let rewritten =
        support::object(r#"{"file_id":"rewritten","custom_llm_provider":"azure","stream":false}"#);
    assert_eq!(
        text(&rewritten, "file_id").unwrap_or(&call.file_id),
        "rewritten"
    );
    assert_eq!(
        text(&rewritten, "custom_llm_provider").unwrap_or(&call.provider),
        "azure"
    );
    assert_eq!(stream(&rewritten), Some(false));
    let empty = support::object("{}");
    assert_eq!(text(&empty, "file_id").unwrap_or(&call.file_id), "route-id");
    assert_eq!(
        text(&empty, "custom_llm_provider").unwrap_or(&call.provider),
        "openai"
    );
    assert_eq!(stream(&empty), None);
    let wrong = support::object(r#"{"file_id":1,"custom_llm_provider":null,"stream":"true"}"#);
    assert_eq!(text(&wrong, "file_id").unwrap_or(&call.file_id), "route-id");
    assert_eq!(
        text(&wrong, "custom_llm_provider").unwrap_or(&call.provider),
        "openai"
    );
    assert_eq!(stream(&wrong), None);
}

// an Azure HTTP error is the provider's own status error, with its type, param and code intact
#[test]
fn azure_status_errors_keep_their_fields() {
    let status = StatusError {
        status: 429,
        message: String::from("Error code: 429 - rate limited"),
        error_type: Some(String::from("rate_limit_error")),
        param: Some(String::from("file_id")),
        code: Some(String::from("429")),
    };
    let error = FileContentError::Dispatch(DispatchError::Azure(AzureFilesError::Files {
        source: FilesError::Status(Box::new(status)),
    }));
    let OpenFailure::Status(kept) = failure(error) else {
        panic!("the Azure status error stays a status failure");
    };
    assert_eq!(kept.status, 429);
    assert_eq!(kept.error_type.as_deref(), Some("rate_limit_error"));
    assert_eq!(kept.param.as_deref(), Some("file_id"));
    assert_eq!(kept.code.as_deref(), Some("429"));
}

#[test]
fn integers_read_only_json_numbers() {
    let data = support::object(
        r#"{"number":2,"fraction":1.5,"text":"2","null":null,"flag":true,"list":[1],"object":{}}"#,
    );
    assert_eq!(integer(&data, "number"), Some(2_i64));
    assert_eq!(integer(&data, "fraction"), None);
    assert_eq!(integer(&data, "text"), None);
    assert_eq!(integer(&data, "null"), None);
    assert_eq!(integer(&data, "flag"), None);
    assert_eq!(integer(&data, "list"), None);
    assert_eq!(integer(&data, "object"), None);
    assert_eq!(integer(&data, "missing"), None);
}

#[test]
fn texts_read_only_json_strings() {
    let data = support::object(
        r#"{"name":"value","number":1,"null":null,"flag":true,"list":[],"object":{}}"#,
    );
    assert_eq!(text(&data, "name"), Some("value"));
    assert_eq!(text(&data, "number"), None);
    assert_eq!(text(&data, "null"), None);
    assert_eq!(text(&data, "flag"), None);
    assert_eq!(text(&data, "list"), None);
    assert_eq!(text(&data, "object"), None);
    assert_eq!(text(&data, "missing"), None);
}

#[test]
fn text_maps_keep_only_string_entries() {
    let data = support::object(r#"{"headers":{"a":"b","n":1},"flat":"text","missing":null}"#);
    let headers = text_map(&data, "headers").unwrap();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers.get("a").map(String::as_str), Some("b"));
    assert_eq!(headers.get("n"), None);
    assert_eq!(text_map(&data, "flat"), None);
    assert_eq!(text_map(&data, "missing"), None);
}

#[test]
fn environment_variables_expose_secrets_and_keep_unset_names() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("environment_variables:\n  UP: sk-up\n  DOWN: null\n")
    .unwrap();
    let variables = environment_variables(&state_for(&config));
    assert_eq!(variables.len(), 2);
    assert_eq!(variables.get("UP").map(String::as_str), Some("sk-up"));
    assert_eq!(variables.get("DOWN").map(String::as_str), Some(""));
}

#[test]
fn no_providers_expand_no_models() {
    assert!(NoProviders.valid_models(None, None).is_none());
}

#[test]
fn an_http_pre_call_failure_renders_its_detail() {
    let text_detail = pre_call_envelope(&PreCallFailure::Http {
        status: 502,
        detail: JsonValue::String(String::from("boom")),
    });
    assert_eq!(text_detail.status, 502);
    assert_eq!(text_detail.message, "boom");
    let other_detail = pre_call_envelope(&PreCallFailure::Http {
        status: 503,
        detail: JsonValue::from(5_u64),
    });
    assert_eq!(other_detail.status, 503);
    assert_eq!(other_detail.message, "5");
}

#[tokio::test]
async fn the_pre_call_data_starts_from_the_path_file_id() {
    let fixture = support::basic();
    fixture
        .opener
        .replies(vec![Ok(support::buffered_reply(200, &[], b""))]);
    let response = support::send(&fixture, support::get("/v1/files/file-1/content")).await;
    assert_eq!(support::read(response).await.0, StatusCode::OK);
    let seen = fixture.pre_call.seen();
    assert_eq!(
        seen[0].data.get("file_id"),
        Some(&JsonValue::String(String::from("file-1")))
    );
    let calls = support::locked(fixture.opener.calls()).clone();
    assert_eq!(
        calls[0].data.get("file_id"),
        Some(&Json::Text(String::from("file-1")))
    );
}

#[tokio::test]
async fn a_query_model_hint_routes_the_call() {
    let fixture = support::fixture(
        azure_catalog(),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    fixture
        .opener
        .replies(vec![Ok(support::buffered_reply(200, &[], b""))]);
    let response = support::send(
        &fixture,
        support::get("/v1/files/file-7/content?model=azure-model"),
    )
    .await;
    assert_eq!(support::read(response).await.0, StatusCode::OK);
    let calls = support::locked(fixture.opener.calls()).clone();
    assert_eq!(calls[0].file_id, "file-7");
    assert_eq!(calls[0].provider, "azure");
    assert_eq!(fixture.grants.asked(), ["azure-model"]);
}

#[tokio::test]
async fn a_header_model_hint_routes_the_call() {
    let fixture = support::fixture(
        azure_catalog(),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    fixture
        .opener
        .replies(vec![Ok(support::buffered_reply(200, &[], b""))]);
    let request = support::request(
        "GET",
        "/v1/files/file-6/content",
        Some("{}"),
        &[("x-litellm-model", "azure-model")],
        None,
    );
    let response = support::send(&fixture, request).await;
    assert_eq!(support::read(response).await.0, StatusCode::OK);
    let calls = support::locked(fixture.opener.calls()).clone();
    assert_eq!(calls[0].file_id, "file-6");
    assert_eq!(calls[0].provider, "azure");
    assert_eq!(fixture.grants.asked(), ["azure-model"]);
}

fn azure_catalog() -> support::Catalog {
    support::Catalog::with(&[(
        "azure-model",
        r#"{"model":"azure-model","custom_llm_provider":"azure","api_base":"https://az.test","api_key":"sk-az","api_version":"2024-01-01"}"#,
    )])
}

fn opener_provider(opener: &ProductionOpener, model: &str) -> Option<String> {
    let model_cost = opener.model_cost.load();
    let known = BTreeSet::new();
    let custom = BTreeSet::new();
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let context = opener.resolution(&model_cost, &known, &custom);
    let resolved = resolve(&request, &context).ok()?;
    Some(resolved.provider.slug().to_owned())
}

#[test]
fn production_opener_follows_a_swapped_cost_map() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let state = state_for(&config);
    let opener = ProductionOpener::new(&state);
    let model = "file-model-only-the-new-map-lists";
    assert_eq!(opener_provider(&opener, model), None);
    state.shared.model_cost.store(snapshot_over(
        r#"{"file-model-only-the-new-map-lists": {"litellm_provider": "anthropic"}}"#,
    ));
    assert_eq!(
        opener_provider(&opener, model).as_deref(),
        Some("anthropic")
    );
}
