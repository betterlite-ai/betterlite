#![cfg(test)]

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use betterlite_prompts::media::error::MediaError;
use betterlite_vertex::cache_create::error::CacheCreateError;
use betterlite_vertex::endpoint_target::error::EndpointTargetError;
use betterlite_vertex::gemini_call::error::GeminiCallError;
use betterlite_vertex::gemini_http::error::GeminiHttpError;
use betterlite_vertex::gemini_request::error::{BodyError, RequestError};
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::vertex_embedding_call::post::PostError;
use url::Url;

use crate::vertex_dispatch::gemini;
use crate::vertex_dispatch::partner;
use crate::vertex_dispatch::runtime::resolve;
use crate::vertex_partner_dispatch::error::{
    VertexPartnerCompletionError, VertexPartnerPrepareError,
};

use super::call;
use super::execution::unread_secrets;

fn rejection(failure: VertexChatFailure) -> (u16, VertexRejection, String) {
    match failure {
        VertexChatFailure::Rejected {
            status,
            kind,
            message,
        } => (status, kind, message),
        VertexChatFailure::Provider { .. } => {
            panic!("the failure is a rejection, not a provider answer")
        }
        VertexChatFailure::Timeout => panic!("the failure is a rejection, not a timeout"),
        VertexChatFailure::Transport { .. } => {
            panic!("the failure is a rejection, not a transport failure")
        }
        VertexChatFailure::Encode { .. } => {
            panic!("the failure is a rejection, not an encode error")
        }
        VertexChatFailure::Unsupported { .. } => {
            panic!("the failure is a rejection, not an unsupported route")
        }
    }
}

// a request option or credential the shared dispatcher cannot read is rejected with its own kind
#[tokio::test]
async fn runtime_resolve_failures_keep_their_kind() {
    let project = resolve_with(br#"{"messages":[],"vertex_project":true}"#).await;
    let (status, kind, message) = rejection(project);
    assert_eq!((status, kind), (400, VertexRejection::Body));
    assert!(message.contains("vertex_project"));

    let typed = resolve_with(br#"{"messages":[],"vertex_credentials":5}"#).await;
    let (typed_status, typed_kind, typed_message) = rejection(typed);
    assert_eq!(
        (typed_status, typed_kind),
        (400, VertexRejection::Credentials)
    );
    assert!(typed_message.contains("vertex_credentials"));

    let undecoded =
        resolve_with(br#"{"messages":[],"vertex_credentials":"{\"type\":\"authorized_user\"}"}"#)
            .await;
    let (undecoded_status, undecoded_kind, undecoded_message) = rejection(undecoded);
    assert_eq!(
        (undecoded_status, undecoded_kind),
        (400, VertexRejection::Credentials)
    );
    assert!(undecoded_message.contains("vertex_credentials"));
}

async fn resolve_with(source: &[u8]) -> VertexChatFailure {
    let mut request = call();
    request.request = ChatRequest::parse(source).expect("the request parses");
    resolve(
        &unread_secrets(),
        &request,
        &VertexDispatchSettings::default(),
    )
    .await
    .expect_err("the setting is rejected")
}

// the cache, body and inline media stages each answer their own status under their own kind
#[test]
fn gemini_request_failures_keep_their_kind() {
    let cache = gemini::failure(GeminiCallError::Request(RequestError::Cache(
        CacheCreateError::Http {
            status: 429,
            message: String::from("slow down"),
        },
    )));
    assert_eq!(
        rejection(cache),
        (
            429,
            VertexRejection::Cache,
            String::from("the cached content create request returned HTTP 429: slow down")
        )
    );

    let body = gemini::failure(GeminiCallError::Request(RequestError::Body(
        BodyError::Field("messages", "a list"),
    )));
    let (status, kind, message) = rejection(body);
    assert_eq!((status, kind), (400, VertexRejection::Body));
    assert_eq!(message, "`messages` must be a list");

    let inline = gemini::failure(GeminiCallError::Request(RequestError::Inline(
        MediaError::MissingDataPrefix,
    )));
    let (inline_status, inline_kind, inline_message) = rejection(inline);
    assert_eq!(
        (inline_status, inline_kind),
        (400, VertexRejection::InlineMedia)
    );
    assert_eq!(inline_message, "the data URL does not start with data:");
}

// the URL, flag and credential stages of the HTTP call keep their own kinds
#[test]
fn gemini_http_failures_keep_their_kind() {
    let credentials = gemini::failure(GeminiCallError::Http(GeminiHttpError::Credentials {
        source: CredentialCacheError::MissingCredentials,
    }));
    assert_eq!(
        rejection(credentials),
        (
            500,
            VertexRejection::Credentials,
            String::from("Could not resolve credentials")
        )
    );

    let target = gemini::failure(GeminiCallError::Http(GeminiHttpError::Target {
        source: EndpointTargetError::Project,
    }));
    assert_eq!(
        rejection(target),
        (
            400,
            VertexRejection::Target,
            String::from("vertex_project is required")
        )
    );

    let flag = gemini::failure(GeminiCallError::Http(GeminiHttpError::Flag {
        field: "use_psc_endpoint_format",
    }));
    assert_eq!(
        rejection(flag),
        (
            400,
            VertexRejection::Flag,
            String::from("the use_psc_endpoint_format value must be true or false")
        )
    );
}

// a URL or header the outbound request refuses is its own kind, not a transport failure
#[test]
fn a_refused_transport_request_keeps_its_kind() {
    let invalid = Url::parse("::").expect_err("the URL is invalid");
    let refused = gemini::failure(GeminiCallError::Http(GeminiHttpError::Transport {
        source: PostError::Url(invalid),
    }));
    let (status, kind, message) = rejection(refused);
    assert_eq!((status, kind), (400, VertexRejection::Refused));
    assert!(message.starts_with("the request URL is not valid"));
}

// the partner's credential and flag stages keep their kinds
#[test]
fn partner_credential_and_flag_failures_keep_their_kind() {
    let configured = partner::failure(VertexPartnerCompletionError::Configured(VertexTokenError {
        message: String::from("the credential is not a document"),
    }));
    assert_rejected(
        configured,
        500,
        VertexRejection::Credentials,
        "the credential is not a document",
    );

    let cache = partner::failure(VertexPartnerCompletionError::Credentials(
        CredentialCacheError::MissingCredentials,
    ));
    assert_rejected(
        cache,
        500,
        VertexRejection::Credentials,
        "Could not resolve credentials",
    );

    let flag = partner::failure(VertexPartnerCompletionError::Prepare(
        VertexPartnerPrepareError::Flag(VertexAiError {
            status_code: 400,
            message: String::from("optional_params.stream must be a boolean"),
            headers: None,
        }),
    ));
    assert_rejected(
        flag,
        400,
        VertexRejection::Flag,
        "optional_params.stream must be a boolean",
    );
}

// the partner's model selection and target stages keep their kinds
#[test]
fn partner_model_and_target_failures_keep_their_kind() {
    let model = partner::failure(VertexPartnerCompletionError::Prepare(
        VertexPartnerPrepareError::Model(VertexAiError {
            status_code: 500,
            message: String::from("Unknown partner model: gemini-2.0-flash"),
            headers: None,
        }),
    ));
    assert_rejected(
        model,
        500,
        VertexRejection::Catalog,
        "Unknown partner model: gemini-2.0-flash",
    );

    let target = partner::failure(VertexPartnerCompletionError::Prepare(
        VertexPartnerPrepareError::Target(VertexAiError {
            status_code: 500,
            message: String::from("vertex_project is required"),
            headers: None,
        }),
    ));
    assert_rejected(
        target,
        500,
        VertexRejection::Target,
        "vertex_project is required",
    );
}

fn assert_rejected(failure: VertexChatFailure, status: u16, kind: VertexRejection, message: &str) {
    let (rejected_status, rejected_kind, rejected_message) = rejection(failure);
    assert_eq!((rejected_status, rejected_kind), (status, kind));
    assert_eq!(rejected_message, message);
}

// a provider answer is still the provider's own body, not a dispatch rejection
#[test]
fn a_provider_answer_is_not_a_rejection() {
    let answer = partner::failure(VertexPartnerCompletionError::Execute(VertexAiError {
        status_code: 429,
        message: String::from("denied"),
        headers: None,
    }));
    let VertexChatFailure::Provider { status, .. } = answer else {
        panic!("an executed provider error stays a provider answer");
    };
    assert_eq!(status, 429);
}
