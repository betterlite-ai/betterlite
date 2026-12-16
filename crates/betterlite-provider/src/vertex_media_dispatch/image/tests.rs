#![cfg(test)]
use super::{Action, Image};
use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::vertex_image_identity::settings::ImageIdentitySettings;
use betterlite_vertex::vertex_image_identity::target::ImageTarget;
use http::HeaderMap;
use rstest::rstest;
use std::time::Duration;

const IMAGEN: &str = r#"{"predictions":[{"bytesBase64Encoded":"YWJj"}]}"#;
const GEMINI: &str = r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"YWJj"}}]}}]}"#;
#[rstest]
#[case::imagen_generation("imagen-3.0-generate-002", false, "sampleCount", IMAGEN)]
#[case::gemini_generation("gemini-2.5-flash-image", false, "candidateCount", GEMINI)]
#[case::imagen_edit("imagen-3.0-capability-001", true, "REFERENCE_TYPE_MASK", IMAGEN)]
#[case::gemini_edit("gemini-2.5-flash-image", true, "image/gif", GEMINI)]
fn image_dialects(
    #[case] model: &str,
    #[case] edit: bool,
    #[case] field: &str,
    #[case] response: &str,
) {
    let identity = ImageIdentitySettings::default();
    let shaping = Settings::default();
    let params = VertexParams {
        project: Some("demo-project"),
        location: Some("us-east1"),
        credentials: None,
        ai_project: None,
        ai_location: None,
        ai_credentials: None,
    };
    let image = Image {
        target: ImageTarget {
            model,
            api_base: Some("https://vertex.test"),
            params,
        },
        identity: &identity,
        shaping: &shaping,
        timeout: Duration::from_secs(8),
        created: 41,
    };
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
    let prepared = image.prepare(action, &options).unwrap();
    if field == "REFERENCE_TYPE_MASK" {
        assert_eq!(
            prepared.url,
            "https://vertex.test/v1/projects/demo-project/locations/us-east1/publishers/google/models/imagen-3.0-capability-001:predict"
        );
    } else {
        assert_eq!(prepared.url, "https://vertex.test");
    }
    assert!(std::str::from_utf8(&prepared.body).unwrap().contains(field));
    let reply = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: response.as_bytes().to_vec(),
    };
    let (decoded, _body) = prepared.dialect.decode(&reply, 41).unwrap();
    assert_eq!(decoded.created, 41);
    assert_eq!(
        decoded.data.first().unwrap().b64_json.as_deref(),
        Some("YWJj")
    );
}
