#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_core::api::realtime_http_calls::error::{RealtimeHttpCallsError, RecordError};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_provider::api::realtime_http_transport::error::{
    ProviderError, RealtimeHttpError, StatusFailure, TimeoutFailure,
};
use indexmap::IndexMap;
use secrecy::ExposeSecret;
use serde_json::Number;

use super::{ConvertError, Payload, calls, client_secret, http_failure};

// _arealtime's convert step: the scope stands in for the client websocket's headers
fn connect(
    payload: &str,
    scope: &WebSocketScope,
) -> Result<super::arealtime::ConnectArguments, ConvertError> {
    super::arealtime::connect(arguments(payload), scope)
}

// One payload the way main.py writes it: the arguments object and nothing else
fn arguments(payload: &str) -> super::Arguments {
    serde_json::from_str::<Payload>(payload).unwrap().arguments
}

#[test]
fn request_client_secret_keeps_its_arguments() {
    let payload = r#"{"arguments":{"model":"gpt-4o-realtime-preview","session":{"type":"realtime","model":"m"},"expires_after":{"anchor":"created_at","seconds":60},"timeout":30.0,"litellm_logging_obj":{"call_type":"realtime"}}}"#;
    let request = client_secret(arguments(payload));
    assert_eq!(
        request.common.model.as_deref(),
        Some("gpt-4o-realtime-preview")
    );
    assert_eq!(request.common.timeout, Some(30.0_f64));
    assert_eq!(
        request.session,
        Some(Json::Object(IndexMap::from([
            (String::from("type"), Json::Text(String::from("realtime"))),
            (String::from("model"), Json::Text(String::from("m"))),
        ])))
    );
    assert_eq!(
        request.expires_after,
        Some(Json::Object(IndexMap::from([
            (
                String::from("anchor"),
                Json::Text(String::from("created_at"))
            ),
            (String::from("seconds"), Json::Number(Number::from(60_i64))),
        ])))
    );
    assert!(request.common.kwargs.contains_key("litellm_logging_obj"));
}

#[test]
fn request_transcription_keeps_the_session_body() {
    let payload = r#"{"arguments":{"model":"gpt-realtime-whisper","transcription_session":{"input_audio_transcription":{"model":"gpt-4o-transcribe"}}}}"#;
    let request = super::transcription(arguments(payload));
    assert_eq!(
        request.common.model.as_deref(),
        Some("gpt-realtime-whisper")
    );
    assert_eq!(
        request.transcription_session,
        Some(Json::Object(IndexMap::from([(
            String::from("input_audio_transcription"),
            Json::Object(IndexMap::from([(
                String::from("model"),
                Json::Text(String::from("gpt-4o-transcribe")),
            )])),
        )])))
    );
}

#[test]
fn request_calls_requires_the_ephemeral_key() {
    let payload = r#"{"arguments":{"model":"gpt-4o-realtime-preview"}}"#;
    let error = calls(arguments(payload), vec![b"sdp".to_vec()])
        .err()
        .unwrap();
    assert!(matches!(
        error,
        ConvertError::Missing("openai_ephemeral_key")
    ));
}

#[test]
fn request_calls_takes_the_sdp_from_the_last_blob() {
    let payload = r#"{"arguments":{"openai_ephemeral_key":"ek_1","model":"gpt-4o-realtime-preview","session":{"type":"realtime"}}}"#;
    let request = calls(arguments(payload), vec![b"offer".to_vec()]).unwrap();
    assert_eq!(request.ephemeral_key.as_str(), "ek_1");
    assert_eq!(request.sdp, b"offer".to_vec());
    assert_eq!(
        request.session,
        Some(Json::Object(IndexMap::from([(
            String::from("type"),
            Json::Text(String::from("realtime")),
        )])))
    );
}

#[test]
fn error_provider_keeps_class_status_and_headers() {
    let failure = http_failure(&RealtimeHttpCallsError::Dispatch(
        RealtimeHttpError::Provider(ProviderError {
            status_code: 401,
            message: String::from("no key"),
            headers: BTreeMap::from([(
                String::from("x-request-id"),
                Json::Text(String::from("r1")),
            )]),
            status_code_is_synthesized: false,
        }),
    ));
    assert_eq!(failure.kind.as_str(), "BaseLLMException");
    assert_eq!(failure.message.as_str(), "no key");
    assert_eq!(failure.status_code, Some(401));
    assert_eq!(
        failure.headers,
        Some(BTreeMap::from([(
            String::from("x-request-id"),
            String::from("r1")
        )]))
    );
}

#[test]
fn error_status_is_the_masked_status_error() {
    let failure = http_failure(&RealtimeHttpCallsError::Dispatch(
        RealtimeHttpError::Status(StatusFailure {
            status_code: 500,
            message: String::from("boom"),
            headers: BTreeMap::new(),
        }),
    ));
    assert_eq!(failure.kind.as_str(), "MaskedHTTPStatusError");
    assert_eq!(failure.status_code, Some(500));
}

#[test]
fn error_timeout_is_litellm_timeout() {
    let failure = http_failure(&RealtimeHttpCallsError::Dispatch(
        RealtimeHttpError::Timeout(TimeoutFailure {
            message: String::from("litellm.Timeout: Connection timed out. Timeout passed=1"),
        }),
    ));
    assert_eq!(failure.kind.as_str(), "Timeout");
    assert_eq!(failure.status_code, None);
}

#[test]
fn error_resolution_is_a_bad_request() {
    let failure = http_failure(&RealtimeHttpCallsError::Resolution(
        ResolutionError::MissingProvider {
            model: String::from("gpt-4o-realtime-preview"),
        },
    ));
    assert_eq!(failure.kind.as_str(), "BadRequestError");
    assert_eq!(failure.status_code, Some(400));
}

#[test]
fn error_transport_is_a_connection_error() {
    let failure = http_failure(&RealtimeHttpCallsError::Dispatch(
        RealtimeHttpError::Transport(TransportError::BodyTooLarge { limit: 8 }),
    ));
    assert_eq!(failure.kind.as_str(), "APIConnectionError");
    assert_eq!(failure.status_code, None);
}

// one payload the way main.py writes it: every declared kwarg _arealtime accepts
const NAMED_KWARGS: &str = r#"{"arguments":{"model":"openai/gpt-4o-realtime-preview","api_base":"https://api.example.test/v1","api_key":"sk-test","api_version":"2024-10-01","azure_ad_token":"ad-token","generic_api_base":"https://generic.example.test","generic_api_version":"gv1","generic_realtime_protocol":"grp","timeout":12.5,"query_params":{"model":"gpt-4o-realtime-preview","intent":"transcription"},"headers":{"x-custom":"one"},"extra_headers":{"x-extra":"two"},"user":"user-1","metadata":{"trace":"m1"},"litellm_metadata":{"session":"s1"},"guardrails":["pii"],"user_api_key_dict":{"api_key":"hashed"},"realtime_protocol":"openai","vertex_credentials":{"type":"service_account"},"vertex_ai_credentials":{"type":"authorized_user"},"vertex_project":"proj","vertex_ai_project":"ai-proj","vertex_location":"us-central1","vertex_ai_location":"us-east1","aws_region_name":"us-west-2","aws_access_key_id":"AKID","aws_secret_access_key":"secret","aws_session_token":"token","aws_role_name":"role","aws_session_name":"session","aws_profile_name":"profile","aws_web_identity_token":"identity","aws_sts_endpoint":"https://sts.example.test","aws_bedrock_runtime_endpoint":"https://bedrock.example.test","aws_external_id":"external","aws_session_tags":[{"key":"team","value":"core"}],"tenant_id":"tenant","client_id":"client","client_secret":"secret2","azure_username":"user@example.test","azure_password":"password","azure_scope":"scope/.default","litellm_logging_obj":{"call_type":"realtime"}}}"#;

#[test]
fn arealtime_named_kwargs_reach_the_connect_params() {
    let request = connect(NAMED_KWARGS, &WebSocketScope::default()).unwrap();
    assert_eq!(request.model.as_str(), "openai/gpt-4o-realtime-preview");
    let params = &request.params;
    assert_eq!(
        params.api_base.as_deref(),
        Some("https://api.example.test/v1")
    );
    assert_eq!(
        params.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-test")
    );
    assert_eq!(params.api_version.as_deref(), Some("2024-10-01"));
    assert_eq!(params.timeout, Some(12.5_f64));
    assert_eq!(params.user.as_deref(), Some("user-1"));
    assert_eq!(
        params.metadata,
        Some(IndexMap::from([(
            String::from("trace"),
            Json::Text(String::from("m1"))
        )]))
    );
    assert_eq!(
        params.guardrails,
        Some(Json::List(vec![Json::Text(String::from("pii"))]))
    );
    assert_eq!(params.realtime_protocol.as_deref(), Some("openai"));
    assert_eq!(
        params.generic_api_base.as_deref(),
        Some("https://generic.example.test")
    );
    assert_eq!(params.generic_api_version.as_deref(), Some("gv1"));
    assert_eq!(params.generic_realtime_protocol.as_deref(), Some("grp"));
}

#[test]
fn arealtime_declared_headers_and_secrets_reach_the_connect_params() {
    let request = connect(NAMED_KWARGS, &WebSocketScope::default()).unwrap();
    let params = &request.params;
    assert_eq!(
        params
            .azure_ad_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("ad-token")
    );
    assert_eq!(
        params.headers,
        Some(BTreeMap::from([(
            String::from("x-custom"),
            Json::Text(String::from("one"))
        )]))
    );
    assert_eq!(
        params.extra_headers,
        Some(BTreeMap::from([(
            String::from("x-extra"),
            Json::Text(String::from("two"))
        )]))
    );
    assert_eq!(
        params
            .aws_access_key_id
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("AKID")
    );
    assert_eq!(params.azure_scope.as_deref(), Some("scope/.default"));
}

#[test]
fn arealtime_cloud_names_and_the_query_reach_the_connect_params() {
    let request = connect(NAMED_KWARGS, &WebSocketScope::default()).unwrap();
    let params = &request.params;
    assert_eq!(params.vertex_project.as_deref(), Some("proj"));
    assert_eq!(params.vertex_ai_location.as_deref(), Some("us-east1"));
    assert_eq!(params.aws_region_name.as_deref(), Some("us-west-2"));
    let query: Vec<&str> = request
        .query_params
        .as_ref()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(query, vec!["model", "intent"]);
    assert_eq!(
        request.litellm_params.get("api_base"),
        Some(&Json::Text(String::from("https://api.example.test/v1")))
    );
    assert!(!request.client_sent_beta);
}

#[test]
fn arealtime_declared_vertex_and_metadata_json_reach_the_connect_params() {
    let request = connect(NAMED_KWARGS, &WebSocketScope::default()).unwrap();
    let params = &request.params;
    assert_eq!(
        params.litellm_metadata,
        Some(IndexMap::from([(
            String::from("session"),
            Json::Text(String::from("s1"))
        )]))
    );
    assert_eq!(
        params.user_api_key_dict,
        Some(Json::Object(IndexMap::from([(
            String::from("api_key"),
            Json::Text(String::from("hashed"))
        )])))
    );
    assert_eq!(
        params.vertex_credentials,
        Some(Json::Object(IndexMap::from([(
            String::from("type"),
            Json::Text(String::from("service_account"))
        )])))
    );
    assert_eq!(
        params.vertex_ai_credentials,
        Some(Json::Object(IndexMap::from([(
            String::from("type"),
            Json::Text(String::from("authorized_user"))
        )])))
    );
    assert_eq!(params.vertex_ai_project.as_deref(), Some("ai-proj"));
    assert_eq!(params.vertex_location.as_deref(), Some("us-central1"));
}

#[test]
fn arealtime_aws_secrets_and_names_reach_the_connect_params() {
    let request = connect(NAMED_KWARGS, &WebSocketScope::default()).unwrap();
    let params = &request.params;
    assert_eq!(
        params
            .aws_secret_access_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("secret")
    );
    assert_eq!(
        params
            .aws_session_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("token")
    );
    assert_eq!(params.aws_role_name.as_deref(), Some("role"));
    assert_eq!(params.aws_session_name.as_deref(), Some("session"));
    assert_eq!(params.aws_profile_name.as_deref(), Some("profile"));
    assert_eq!(
        params
            .aws_web_identity_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("identity")
    );
}

#[test]
fn arealtime_aws_endpoints_and_tags_reach_the_connect_params() {
    let request = connect(NAMED_KWARGS, &WebSocketScope::default()).unwrap();
    let params = &request.params;
    assert_eq!(
        params.aws_sts_endpoint.as_deref(),
        Some("https://sts.example.test")
    );
    assert_eq!(
        params.aws_bedrock_runtime_endpoint.as_deref(),
        Some("https://bedrock.example.test")
    );
    assert_eq!(params.aws_external_id.as_deref(), Some("external"));
    let tags = Json::List(vec![Json::Object(IndexMap::from([
        (String::from("key"), Json::Text(String::from("team"))),
        (String::from("value"), Json::Text(String::from("core"))),
    ]))]);
    assert_eq!(params.aws_session_tags, Some(tags));
}

#[test]
fn arealtime_azure_session_kwargs_reach_the_connect_params() {
    let request = connect(NAMED_KWARGS, &WebSocketScope::default()).unwrap();
    let params = &request.params;
    assert_eq!(params.tenant_id.as_deref(), Some("tenant"));
    assert_eq!(params.client_id.as_deref(), Some("client"));
    assert_eq!(params.azure_username.as_deref(), Some("user@example.test"));
    assert_eq!(
        params
            .client_secret
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("secret2")
    );
    assert_eq!(
        params
            .azure_password
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("password")
    );
}

#[test]
fn arealtime_drops_an_unknown_key_and_reads_null_as_absent() {
    let payload = r#"{"arguments":{"model":"gpt-4o-realtime-preview","metadata":null,"user":null,"litellm_logging_obj":{"call_type":"realtime"},"not_a_param":7}}"#;
    let request = connect(payload, &WebSocketScope::default()).unwrap();
    assert_eq!(request.params.metadata, None);
    assert_eq!(request.params.user, None);
    assert_eq!(request.litellm_params.get("api_base"), Some(&Json::Null));
}

#[test]
fn arealtime_reads_the_openai_beta_scope_header() {
    let payload = r#"{"arguments":{"model":"gpt-4o-realtime-preview"}}"#;
    let scope = WebSocketScope {
        headers: vec![(String::from("openai-beta"), String::from("realtime=v1"))],
    };
    let request = connect(payload, &scope).unwrap();
    assert!(request.client_sent_beta);
    let plain = connect(payload, &WebSocketScope::default()).unwrap();
    assert!(!plain.client_sent_beta);
}

#[test]
fn arealtime_requires_the_model_and_a_typed_declared_key() {
    let payload = r#"{"arguments":{"api_key":"sk-test"}}"#;
    let missing = connect(payload, &WebSocketScope::default()).err().unwrap();
    assert!(matches!(missing, ConvertError::Missing("model")));
    let wrong = r#"{"arguments":{"model":"gpt-4o-realtime-preview","metadata":"nope"}}"#;
    let declared = connect(wrong, &WebSocketScope::default()).err().unwrap();
    assert!(matches!(
        declared,
        ConvertError::Declared { key: "metadata" }
    ));
}

#[test]
fn error_record_is_a_value_error() {
    let source = serde_json::from_str::<i32>("not a number").unwrap_err();
    let failure = http_failure(&RealtimeHttpCallsError::Record(RecordError::Invalid {
        field: "session",
        source,
    }));
    assert_eq!(failure.kind.as_str(), "ValueError");
}
