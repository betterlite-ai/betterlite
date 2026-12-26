#![cfg(test)]

use super::{VertexImages, identity_settings};
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_image_identity_settings::{
    ImageIdentityEnvironment, ImageIdentityModule, ImageIdentitySecrets,
    VertexImageIdentitySettings,
};
use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_core::api::vertex_media_bindings::image_media::ImageMediaPort as _;
use betterlite_core::operation::image_edit::{ImageEditCall as _, ImageEditFiles};
use betterlite_core::operation::image_generation::{ImageGenerationCall as _, ImageRouteFailure};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::base_builder;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::image_generation::reply::ImageReplyError;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_vertex::credential_sources::sdk::{CredentialClock, SystemClock};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::vertex_image_identity::settings::ImageIdentitySettings;
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use std::future::Future;
use std::future::ready;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

use crate::operation::OperationError;
use crate::vertex_media_dispatch::image::ImageError;

const IMAGEN_RESPONSE: &str = r#"{"predictions":[{"bytesBase64Encoded":"YWJj"}]}"#;
const GEMINI_RESPONSE: &str =
    r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"YWJj"}}]}}]}"#;

struct NoAuth;

type AuthFuture<'borrow, Value> =
    Pin<Box<dyn Future<Output = Result<Value, CredentialCacheError>> + Send + 'borrow>>;

impl CredentialExecutor for NoAuth {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> AuthFuture<'borrow, LoadedCredential> {
        panic!("a custom image endpoint needs no credential lookup");
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> AuthFuture<'borrow, CredentialSnapshot> {
        panic!("a custom image endpoint needs no credential refresh");
    }
}

struct Captured {
    url: String,
    headers: HeaderMap,
    body: Vec<u8>,
    deadline: Duration,
}

struct Wire {
    status: u16,
    response: &'static str,
    captured: Mutex<Option<Captured>>,
}

impl Wire {
    fn new(status: u16, response: &'static str) -> Self {
        Self {
            status,
            response,
            captured: Mutex::new(None),
        }
    }

    fn take(&self) -> Captured {
        self.captured
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| panic!("the transport captured no request"))
    }
}

impl TranscriptionTransport for Wire {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        ready(()).await;
        let RequestBody::Json(body) = request.body else {
            panic!("expected a JSON image request");
        };
        *self.captured.lock().unwrap() = Some(Captured {
            url: request.url.to_string(),
            headers: request.headers,
            body,
            deadline: request.deadline,
        });
        Ok(UpstreamResponse {
            status: self.status,
            headers: HeaderMap::new(),
            body: self.response.as_bytes().to_vec(),
        })
    }
}

fn fixture_port(wire: Wire) -> VertexImages<Wire> {
    VertexImages {
        identity: Ok(ImageIdentitySettings::default()),
        shaping: Settings::default(),
        cache: CredentialCache::new(Arc::new(SystemClock), Arc::new(NoAuth)),
        transport: wire,
        clock: Arc::new(FixedClock),
    }
}

struct FixedClock;

impl CredentialClock for FixedClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(1_700_000_000))
            .unwrap()
    }
}

fn deployment(model: &str) -> ChatDeployment {
    ChatDeployment {
        model_group: "images".to_owned(),
        litellm_model: model.to_owned(),
        provider: Provider::Unsupported {
            model: model.to_owned(),
        },
        vertex_project: Some("demo-project".to_owned()),
        vertex_location: Some("us-east1".to_owned()),
        vertex_credentials: None,
        vertex_project_alias: None,
        vertex_location_alias: None,
        vertex_credentials_alias: None,
        vertex_project_secondary: None,
        vertex_location_secondary: None,
        vertex_credentials_secondary: None,
        base_model: None,
        api_base: "https://vertex.test".to_owned(),
        endpoint: Url::parse("https://vertex.test").unwrap(),
        authorization: None,
        api_key: None,
        organization: None,
        timeout: Duration::from_secs(8),
        timeout_seconds: 8.0,
        model_id: "image".to_owned(),
        weight: 1,
        rpm: 0,
        tpm: 0,
        global_drop_params: false,
        drop_policy: DeploymentDropPolicy::default(),
        request_params: DeploymentRequestParams::default(),
        use_xai_oauth: false,
    }
}

fn body_text(body: &[u8]) -> String {
    String::from_utf8(body.to_vec()).unwrap()
}

#[rstest]
#[case::vertex_ai("vertex_ai/imagen-3.0-generate-002", true)]
#[case::vertex_ai_beta("vertex_ai_beta/imagen-3.0-generate-002", true)]
#[case::gemini("gemini/imagen-3.0-generate-002", false)]
#[case::openai("openai/dall-e-3", false)]
fn handles_only_vertex_models(#[case] model: &str, #[case] expected: bool) {
    let images = fixture_port(Wire::new(200, IMAGEN_RESPONSE));
    assert_eq!(images.handles(&deployment(model)), expected);
}

fn identity_pair() -> ImageIdentitySettings {
    let configured = VertexImageIdentitySettings {
        environment: ImageIdentityEnvironment {
            project: Some("env-project".to_owned()),
            location: Some("env-location".to_owned()),
            legacy_location: Some("legacy-location".to_owned()),
            credentials: Some(ConfiguredCredentials::Text(SecretString::from("env-cred"))),
            application_credentials: Some(ConfiguredCredentials::Text(SecretString::from(
                "adc-cred",
            ))),
        },
        module: ImageIdentityModule {
            project: Some("module-project".to_owned()),
            location: Some("module-location".to_owned()),
            credentials: Some(ConfiguredCredentials::Text(SecretString::from(
                "module-cred",
            ))),
        },
        secrets: ImageIdentitySecrets {
            project: Some("secret-project".to_owned()),
            location: Some("secret-location".to_owned()),
            legacy_location: Some("secret-legacy".to_owned()),
            credentials: Some(ConfiguredCredentials::Text(SecretString::from(
                "secret-cred",
            ))),
        },
    };
    identity_settings(&configured)
}

fn assert_environment(settings: &ImageIdentitySettings) {
    assert_eq!(settings.environment.project.as_deref(), Some("env-project"));
    assert_eq!(
        settings.environment.location.as_deref(),
        Some("env-location")
    );
    assert_eq!(
        settings.environment.legacy_location.as_deref(),
        Some("legacy-location")
    );
    assert_eq!(
        settings
            .environment
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("env-cred")
    );
    assert_eq!(
        settings
            .environment
            .application_credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("adc-cred")
    );
}

fn assert_module_and_secrets(settings: &ImageIdentitySettings) {
    assert!(settings.instance.project.is_none());
    assert!(settings.instance.location.is_none());
    assert!(settings.instance.credentials.is_none());
    assert_eq!(settings.module.project.as_deref(), Some("module-project"));
    assert_eq!(settings.module.location.as_deref(), Some("module-location"));
    assert_eq!(
        settings
            .module
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("module-cred")
    );
    assert_eq!(settings.secrets.project.as_deref(), Some("secret-project"));
    assert_eq!(
        settings.secrets.location.as_deref(),
        Some("secret-location")
    );
    assert_eq!(
        settings.secrets.legacy_location.as_deref(),
        Some("secret-legacy")
    );
    assert_eq!(
        settings
            .secrets
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("secret-cred")
    );
}

#[test]
fn identity_settings_copies_every_tier() {
    let settings = identity_pair();
    assert_environment(&settings);
    assert_module_and_secrets(&settings);
}

#[rstest]
#[case::imagen(
    "vertex_ai/imagen-3.0-generate-002",
    IMAGEN_RESPONSE,
    r#"{"instances":[{"prompt":"a red bike"}],"parameters":{"sampleCount":1}}"#
)]
#[case::gemini(
    "vertex_ai/gemini-2.5-flash-image",
    GEMINI_RESPONSE,
    r#"{"contents":[{"role":"user","parts":[{"text":"a red bike"}]}],"generationConfig":{"responseModalities":["IMAGE"]}}"#
)]
#[tokio::test]
async fn generation_writes_vertex_request(
    #[case] model: &str,
    #[case] response: &'static str,
    #[case] expected_body: &str,
) {
    let images = fixture_port(Wire::new(200, response));
    let result = images
        .generate(deployment(model), "a red bike", &ImageParams::new())
        .await
        .unwrap();
    let captured = images.transport.take();
    assert_eq!(captured.url, "https://vertex.test/");
    assert_eq!(captured.deadline, Duration::from_secs(8));
    assert!(!captured.headers.contains_key("authorization"));
    assert_eq!(body_text(&captured.body), expected_body);
    assert_eq!(
        result.reply.data.first().unwrap().b64_json.as_deref(),
        Some("YWJj")
    );
    assert_eq!(result.reply.created, 1_700_000_000_i64);
}

#[tokio::test]
async fn generation_keeps_vertex_credentials_out_of_the_imagen_parameters() {
    let images = fixture_port(Wire::new(200, IMAGEN_RESPONSE));
    let mut pinned = deployment("vertex_ai/imagen-3.0-generate-002");
    pinned.vertex_credentials = Some(SecretString::from(
        r#"{"type": "service_account", "private_key": "secret"}"#,
    ));
    images
        .generate(pinned, "a red bike", &ImageParams::new())
        .await
        .unwrap();
    let captured = images.transport.take();
    assert_eq!(
        body_text(&captured.body),
        r#"{"instances":[{"prompt":"a red bike"}],"parameters":{"sampleCount":1}}"#
    );
}

#[tokio::test]
async fn generation_strips_usage_aliases_from_body() {
    let response = r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"YWJj"}}]}}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":8,"totalTokenCount":12,"promptTokensDetails":[{"modality":"TEXT","tokenCount":4}]}}"#;
    let images = fixture_port(Wire::new(200, response));
    let result = images
        .generate(
            deployment("vertex_ai/gemini-2.5-flash-image"),
            "a red bike",
            &ImageParams::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.reply.usage.input_tokens, 4);
    assert_eq!(result.reply.usage.output_tokens, 8);
    assert_eq!(result.reply.usage.total_tokens, 12);
    let Json::Object(fields) = &result.body else {
        panic!("the image reply body is not an object");
    };
    let Some(Json::Object(usage)) = fields.get("usage") else {
        panic!("the image reply body has no usage object");
    };
    assert!(!usage.contains_key("prompt_tokens"));
    assert!(!usage.contains_key("prompt_tokens_details"));
    assert!(!usage.contains_key("completion_tokens"));
    assert!(!usage.contains_key("completion_tokens_details"));
    assert_eq!(
        usage.get("input_tokens"),
        Some(&Json::Number(Number::from(4_i64)))
    );
    assert_eq!(
        usage.get("output_tokens"),
        Some(&Json::Number(Number::from(8_i64)))
    );
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(Number::from(12_i64)))
    );
}

#[rstest]
#[case::imagen(
    "vertex_ai/imagen-3.0-capability-001",
    IMAGEN_RESPONSE,
    "https://vertex.test/v1/projects/demo-project/locations/us-east1/publishers/google/models/imagen-3.0-capability-001:predict",
    r#"{"instances":[{"prompt":"garden","referenceImages":[{"referenceType":"REFERENCE_TYPE_RAW","referenceId":1,"referenceImage":{"bytesBase64Encoded":"R0lGODlh"}},{"referenceType":"REFERENCE_TYPE_MASK","referenceId":2,"referenceImage":{"bytesBase64Encoded":"bWFzaw=="},"maskImageConfig":{"maskMode":"MASK_MODE_USER_PROVIDED","dilation":0.03}}]}],"parameters":{"sampleCount":1,"editMode":"EDIT_MODE_INPAINT_INSERTION","editConfig":{"baseSteps":50},"guidanceScale":7.5,"seed":null}}"#
)]
#[case::gemini(
    "vertex_ai/gemini-2.5-flash-image",
    GEMINI_RESPONSE,
    "https://vertex.test/",
    r#"{"contents":{"role":"USER","parts":[{"inlineData":{"mimeType":"image/gif","data":"R0lGODlh"}},{"text":"garden"}]},"generationConfig":{"response_modalities":["IMAGE"]}}"#
)]
#[tokio::test]
async fn edit_writes_vertex_request(
    #[case] model: &str,
    #[case] response: &'static str,
    #[case] expected_url: &str,
    #[case] expected_body: &str,
) {
    let vertex = fixture_port(Wire::new(200, response));
    let images = [ImageEditFile {
        content: b"GIF89a".to_vec(),
        name: Some("a.gif".to_owned()),
    }];
    let masks = [ImageEditFile {
        content: b"mask".to_vec(),
        name: Some("mask.png".to_owned()),
    }];
    let result = vertex
        .edit(
            deployment(model),
            Some("garden"),
            ImageEditFiles {
                image: Some(&images),
                mask: Some(&masks),
            },
            &ImageParams::new(),
        )
        .await
        .unwrap();
    let captured = vertex.transport.take();
    assert_eq!(captured.url, expected_url);
    assert_eq!(captured.deadline, Duration::from_secs(8));
    assert!(!captured.headers.contains_key("authorization"));
    assert_eq!(body_text(&captured.body), expected_body);
    assert_eq!(
        result.reply.data.first().unwrap().b64_json.as_deref(),
        Some("YWJj")
    );
}

#[tokio::test]
async fn edit_without_image_fails_internal() {
    let images = fixture_port(Wire::new(200, IMAGEN_RESPONSE));
    let masks = [ImageEditFile {
        content: b"mask".to_vec(),
        name: None,
    }];
    let Err(failure) = images
        .edit(
            deployment("vertex_ai/imagen-3.0-capability-001"),
            Some("garden"),
            ImageEditFiles {
                image: None,
                mask: Some(&masks),
            },
            &ImageParams::new(),
        )
        .await
    else {
        panic!("missing image unexpectedly reached the upstream");
    };
    assert_eq!(
        failure,
        ImageRouteFailure::plain(
            500,
            Some("internal_server_error"),
            "aimage_edit() missing 1 required positional argument: 'image'",
        )
    );
}

#[tokio::test]
async fn identity_error_fails_internal() {
    let mut images = fixture_port(Wire::new(200, IMAGEN_RESPONSE));
    images.identity = Err(ConfigError::InvalidScalar {
        path: "VERTEXAI_PROJECT".to_owned(),
        value: false,
    });
    let failure = match images
        .generate(
            deployment("vertex_ai/imagen-3.0-generate-002"),
            "a red bike",
            &ImageParams::new(),
        )
        .await
    {
        Ok(_value) => panic!("expected a failed image result"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure,
        ImageRouteFailure::plain(
            500,
            Some("internal_server_error"),
            "invalid scalar at VERTEXAI_PROJECT",
        )
    );
}

#[rstest]
#[case::bad_request(
    400,
    r#"{"error":{"code":400,"message":"bad input","status":"INVALID_ARGUMENT"}}"#,
    400,
    "invalid_request_error",
    "400"
)]
#[case::unauthorized(
    401,
    r#"{"error":{"code":401,"message":"no auth","status":"UNAUTHENTICATED"}}"#,
    401,
    "authentication_error",
    "401"
)]
#[case::forbidden(
    403,
    r#"{"error":{"code":403,"message":"denied","status":"PERMISSION_DENIED"}}"#,
    403,
    "permission_error",
    "403"
)]
#[case::rate_limit(
    429,
    r#"{"error":{"code":429,"message":"slow down","status":"RESOURCE_EXHAUSTED"}}"#,
    429,
    "throttling_error",
    "429"
)]
#[case::internal(
    500,
    r#"{"error":{"code":500,"message":"boom","status":"INTERNAL"}}"#,
    500,
    "internal_server_error",
    "500"
)]
#[tokio::test]
async fn provider_error_maps_vertex_fields(
    #[case] upstream_status: u16,
    #[case] upstream_body: &'static str,
    #[case] status: u16,
    #[case] error_type: &str,
    #[case] code: &str,
) {
    let images = fixture_port(Wire::new(upstream_status, upstream_body));
    let failure = match images
        .generate(
            deployment("vertex_ai/gemini-2.5-flash-image"),
            "a red bike",
            &ImageParams::new(),
        )
        .await
    {
        Ok(_value) => panic!("expected a failed image result"),
        Err(failure) => failure,
    };
    assert_eq!(failure.status, status);
    assert_eq!(failure.error_type.as_deref(), Some(error_type));
    assert_eq!(failure.param, None);
    assert_eq!(failure.code.as_deref(), Some(code));
    assert_eq!(failure.message, upstream_body);
}

#[tokio::test]
async fn provider_error_status_takes_phrase_mapping() {
    let body = r#"{"error":{"code":500,"message":"Quota exceeded for model","status":"INTERNAL"}}"#;
    let images = fixture_port(Wire::new(500, body));
    let failure = match images
        .generate(
            deployment("vertex_ai/gemini-2.5-flash-image"),
            "a red bike",
            &ImageParams::new(),
        )
        .await
    {
        Ok(_value) => panic!("expected a failed image result"),
        Err(failure) => failure,
    };
    assert_eq!(failure.status, 429);
    assert_eq!(failure.error_type.as_deref(), Some("throttling_error"));
    assert_eq!(failure.code.as_deref(), Some("429"));
}

#[test]
fn reply_object_error_maps_status_message() {
    let failure = ImageError::Reply(ImageReplyError::ResponseObject {
        status: 422,
        message: "bad schema".to_owned(),
    })
    .failure();
    assert_eq!(
        failure,
        ImageRouteFailure {
            status: 422,
            error_type: Some("invalid_request_error".to_owned()),
            param: None,
            code: Some("422".to_owned()),
            message: "bad schema".to_owned(),
        }
    );
}

#[test]
fn timeout_error_maps_to_408() {
    let failure = ImageError::Operation(OperationError::Timeout).failure();
    assert_eq!(failure.status, 408);
    assert_eq!(failure.error_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(failure.code.as_deref(), Some("408"));
}

#[test]
fn connect_timeout_maps_to_408_and_other_transport_errors_to_500() {
    let client = base_builder().build().unwrap();
    let rejected = client.get("http://[::1").build().unwrap_err();
    let timeout = ImageError::Operation(OperationError::Http {
        source: TransportError::ConnectTimeout(rejected),
    })
    .failure();
    assert_eq!(timeout.status, 408);
    assert_eq!(timeout.error_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(timeout.code.as_deref(), Some("408"));
    let expired = client.get("http://[::1").build().unwrap_err();
    let deadline = ImageError::Operation(OperationError::Http {
        source: TransportError::Deadline(expired),
    })
    .failure();
    assert_eq!(deadline.status, 408);
    let transport = ImageError::Operation(OperationError::Http {
        source: TransportError::Closed,
    })
    .failure();
    assert_eq!(transport.status, 500);
    assert_eq!(
        transport.error_type.as_deref(),
        Some("internal_server_error")
    );
    assert_eq!(transport.code.as_deref(), Some("500"));
}
