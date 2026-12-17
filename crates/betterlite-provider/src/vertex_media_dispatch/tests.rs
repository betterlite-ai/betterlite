#![cfg(test)]

use super::{Fetch, VertexMediaPrepared, VertexMediaRequest, VertexMediaResult, Video};
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::vertex_veo_operation::unsupported::UnsupportedOperation;
use betterlite_vertex::vertex_veo_request::create::CreateInput;
use betterlite_vertex::vertex_veo_request::edit::{EditInput, PrefetchedOperation};
use betterlite_vertex::vertex_veo_request::image::ImageInput;
use betterlite_vertex::vertex_veo_request::params::MappedParams;
use jiff::tz::TimeZone;
use rstest::rstest;
use std::io::Cursor;

const BASE: &str = "https://vertex.test/models";
const ID: &str = "projects/p/locations/us/publishers/google/models/veo/operations/123";
const REPLY: &[u8] = br#"{"name":"projects/p/locations/us/publishers/google/models/veo/operations/123","done":true,"response":{"videos":[{"bytesBase64Encoded":"YWJj"}]}}"#;
const UTC: LocalTimeContext = LocalTimeContext {
    zone: TimeZone::UTC,
};

fn created_prepared(image: &mut Cursor<Vec<u8>>) -> VertexMediaPrepared {
    let extra = Object::new();
    let request = Video::Create {
        model: "chosen",
        input: Box::new(CreateInput {
            prompt: "sea",
            api_base: "https://vertex.test/models/chosen",
            extra: &extra,
            mapped: MappedParams {
                image: Some(ImageInput::File(image)),
                parameters: None,
                resolution: None,
                aspect_ratio: None,
                duration_seconds: Some(5),
            },
        }),
    };
    VertexMediaRequest.prepare_video(request).unwrap()
}

#[test]
fn create_uses_image_reader() {
    let mut image = Cursor::new(b"GIF89a".to_vec());
    let prepared = created_prepared(&mut image);
    assert_eq!(
        prepared.url(),
        "https://vertex.test/models/chosen:predictLongRunning"
    );
    assert!(
        serde_json::to_string(&prepared.body)
            .unwrap()
            .contains("image/gif")
    );
}

#[test]
fn create_decodes_operation() {
    let mut image = Cursor::new(b"GIF89a".to_vec());
    let prepared = created_prepared(&mut image);
    let result = prepared
        .decode(REPLY, &VertexSettings::default(), 10, &UTC)
        .unwrap();
    let VertexMediaResult::Video(created) = result else {
        panic!("expected video");
    };
    assert_eq!(created.model.as_deref(), Some("chosen"));
    assert_eq!(created.status, "processing");
    assert!(created.id.starts_with("video_"));
    assert!(
        serde_json::to_string(&created.usage)
            .unwrap()
            .contains("duration_seconds")
    );
}

#[test]
fn edit_uses_prefetched_video() {
    let source: PrefetchedOperation = serde_json::from_slice(REPLY).unwrap();
    let prepared = VertexMediaRequest
        .prepare_video(Video::Edit(EditInput {
            prompt: "storm",
            api_base: BASE,
            video_id: ID,
            prefetched: Some(&source),
            extra_body: None,
        }))
        .unwrap();
    assert_eq!(
        prepared.url(),
        "https://vertex.test/models/veo:predictLongRunning"
    );
    assert!(
        serde_json::to_string(&prepared.body)
            .unwrap()
            .contains("YWJj")
    );
    let result = prepared
        .decode(REPLY, &VertexSettings::default(), 10, &UTC)
        .unwrap();
    let VertexMediaResult::Video(edited) = result else {
        panic!("expected video");
    };
    assert_eq!(edited.model.as_deref(), Some("veo"));
    assert_eq!(edited.status, "processing");
}

#[rstest]
#[case::poll(Fetch::Status, false)]
#[case::download(Fetch::Content, true)]
fn fetches_operation(#[case] operation: Fetch, #[case] download: bool) {
    let prepared = VertexMediaRequest
        .prepare_video(Video::Fetch {
            operation,
            video_id: ID,
            api_base: BASE,
        })
        .unwrap();
    assert_eq!(
        prepared.url(),
        "https://vertex.test/models/veo:fetchPredictOperation"
    );
    assert_eq!(
        prepared.body.get("operationName"),
        Some(&Json::Text(ID.to_owned()))
    );
    match prepared
        .decode(REPLY, &VertexSettings::default(), 10, &UTC)
        .unwrap()
    {
        VertexMediaResult::Video(status) => {
            assert!(!download);
            assert_eq!(status.status, "completed");
            assert_eq!(status.created_at, Some(10));
        }
        VertexMediaResult::Content(bytes) => {
            assert!(download);
            assert_eq!(bytes, b"abc");
        }
    }
}

#[rstest]
#[case(UnsupportedOperation::RemixRequest, "remix")]
#[case(UnsupportedOperation::RemixResponse, "remix")]
#[case(UnsupportedOperation::ListRequest, "list")]
#[case(UnsupportedOperation::ListResponse, "list")]
#[case(UnsupportedOperation::DeleteRequest, "delete")]
#[case(UnsupportedOperation::DeleteResponse, "delete")]
#[case(UnsupportedOperation::CreateCharacterRequest, "create character")]
#[case(UnsupportedOperation::CreateCharacterResponse, "create character")]
#[case(UnsupportedOperation::GetCharacterRequest, "get character")]
#[case(UnsupportedOperation::GetCharacterResponse, "get character")]
#[case(UnsupportedOperation::ExtensionRequest, "extension")]
#[case(UnsupportedOperation::ExtensionResponse, "extension")]
fn rejects_unsupported_operation(#[case] operation: UnsupportedOperation, #[case] action: &str) {
    let error = VertexMediaRequest
        .prepare_video(Video::Unsupported(operation))
        .unwrap_err();
    assert!(error.to_string().contains(action));
}
