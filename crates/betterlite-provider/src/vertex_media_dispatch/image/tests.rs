#![cfg(test)]
use super::{Action, Image};
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::vertex_image_identity::settings::ImageIdentitySettings;
use betterlite_vertex::vertex_image_identity::target::ImageTarget;
use http::HeaderMap;
use rstest::rstest;
use std::future::Future;
use std::future::ready;
use std::pin::Pin;
use std::str;
use std::sync::Arc;
use std::time::Duration;

const IMAGEN: &str = r#"{"predictions":[{"bytesBase64Encoded":"YWJj"}]}"#;
const GEMINI: &str = r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"YWJj"}}]}}]}"#;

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

struct Endpoint<'case> {
    field: &'case str,
    response: &'case str,
}

impl TranscriptionTransport for Endpoint<'_> {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        ready(()).await;
        let path = if self.field == "REFERENCE_TYPE_MASK" {
            "/v1/projects/demo-project/locations/us-east1/publishers/google/models/imagen-3.0-capability-001:predict"
        } else {
            "/"
        };
        assert_eq!(request.url.host_str(), Some("vertex.test"));
        assert_eq!(request.url.path(), path);
        assert_eq!(request.deadline, Duration::from_secs(8));
        assert!(!request.headers.contains_key("authorization"));
        let RequestBody::Json(body) = request.body else {
            panic!("expected image JSON");
        };
        assert!(str::from_utf8(&body).unwrap().contains(self.field));
        Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: self.response.as_bytes().to_vec(),
        })
    }
}

fn dialect_image<'call>(
    model: &'call str,
    identity: &'call ImageIdentitySettings,
    shaping: &'call Settings,
) -> Image<'call> {
    let params = VertexParams {
        project: Some("demo-project"),
        location: Some("us-east1"),
        credentials: None,
        ai_project: None,
        ai_location: None,
        ai_credentials: None,
    };
    Image {
        target: ImageTarget {
            model,
            api_base: Some("https://vertex.test"),
            params,
        },
        identity,
        shaping,
        timeout: Duration::from_secs(8),
        created: 41,
    }
}

#[rstest]
#[case::imagen_generation("imagen-3.0-generate-002", false, "sampleCount", IMAGEN)]
#[case::gemini_generation("gemini-2.5-flash-image", false, "candidateCount", GEMINI)]
#[case::imagen_edit("imagen-3.0-capability-001", true, "REFERENCE_TYPE_MASK", IMAGEN)]
#[case::gemini_edit("gemini-2.5-flash-image", true, "image/gif", GEMINI)]
#[tokio::test]
async fn image_dialects(
    #[case] model: &str,
    #[case] edit: bool,
    #[case] field: &str,
    #[case] response: &str,
) {
    let identity = ImageIdentitySettings::default();
    let shaping = Settings::default();
    let image = dialect_image(model, &identity, &shaping);
    let files = [ImageEditFile {
        content: b"GIF89a".to_vec(),
        name: None,
    }];
    let action = if edit {
        Action::Edit {
            prompt: Some("garden"),
            images: &files,
            mask: files.first(),
        }
    } else {
        Action::Generate {
            prompt: "garden",
            litellm_params: None,
        }
    };
    let options: ImageParams = serde_json::from_str(r#"{"n":2}"#).unwrap();
    let cache = CredentialCache::new(Arc::new(SystemClock), Arc::new(NoAuth));
    let endpoint = Endpoint { field, response };
    let (decoded, _body) = image
        .execute(&endpoint, &cache, action, &options)
        .await
        .unwrap();
    assert_eq!(decoded.created, 41);
    assert_eq!(
        decoded.data.first().unwrap().b64_json.as_deref(),
        Some("YWJj")
    );
}
