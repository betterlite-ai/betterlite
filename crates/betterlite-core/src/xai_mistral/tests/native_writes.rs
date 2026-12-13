#![cfg(test)]
use super::super::native::{Action, Reply, Runtime, native};
use super::*;
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use rstest::rstest;

enum Fixture {
    Upload,
    Create,
    Other(Action<'static>),
}
const JOB: &str =
    r#"{"id":"j","created_at":1,"endpoint":"/v1/chat/completions","status":"QUEUED"}"#;
const ITEM: &str = r#"{"id":"f"}"#;
const LIST: &str = r#"{"data":[{"id":"f"}]}"#;
#[rstest]
#[case::xai_upload("xai", Fixture::Upload, "POST /v1/files ", ITEM)]
#[case::mistral_upload("mistral", Fixture::Upload, "POST /v1/files ", ITEM)]
#[case::create("mistral", Fixture::Create, "POST /v1/batch/jobs ", JOB)]
#[case::retrieve(
    "mistral",
    Fixture::Other(Action::Retrieve("j")),
    "GET /v1/batch/jobs/j ",
    JOB
)]
#[case::xai_delete(
    "xai",
    Fixture::Other(Action::Delete("f")),
    "DELETE /v1/files/f ",
    ITEM
)]
#[case::mistral_delete(
    "mistral",
    Fixture::Other(Action::Delete("f")),
    "DELETE /v1/files/f ",
    ITEM
)]
#[case::mistral_list(
    "mistral",
    Fixture::Other(Action::Read(FilesTarget::Collection)),
    "GET /v1/files ",
    LIST
)]
#[case::xai_list(
    "xai",
    Fixture::Other(Action::Read(FilesTarget::Collection)),
    "GET /v1/files ",
    LIST
)]
#[case::mistral_purpose(
    "mistral",
    Fixture::Other(Action::List(Some("user_data"))),
    "GET /v1/files?purpose=ocr ",
    LIST
)]
#[case::xai_purpose(
    "xai",
    Fixture::Other(Action::List(Some("user_data"))),
    "GET /v1/files ",
    LIST
)]
#[case::content(
    "xai",
    Fixture::Other(Action::Read(FilesTarget::Content("f"))),
    "GET /v1/files/f/content ",
    "binary"
)]
#[case::file(
    "mistral",
    Fixture::Other(Action::Read(FilesTarget::File("f"))),
    "GET /v1/files/f ",
    ITEM
)]
#[tokio::test]
async fn native_writes_and_typed_replies(
    #[case] provider: &str,
    #[case] fixture: Fixture,
    #[case] path: &str,
    #[case] wire: &str,
) {
    let client = proxied_client();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let runtime = Runtime {
        client: &client,
        config: &config,
        limits: WireDecodeLimits {
            max_json_bytes: 1024,
            max_items: 128,
            max_event_bytes: 64,
        },
    };
    let file = FileUploadRequest {
        file: FileData::Direct(FileBody::Bytes(b"content".to_vec())),
        purpose: Some("user_data".to_owned()),
    };
    let create =
        serde_json::from_str(r#"{"input_file_id":"f","endpoint":"/v1/chat/completions"}"#).unwrap();
    let action = match fixture {
        Fixture::Upload => Action::Upload(&file),
        Fixture::Create => Action::Create(&create),
        Fixture::Other(other) => other,
    };
    let server = serve(reply("200 OK", &[("x-id", "fixed")], wire), Duration::ZERO).unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = format!("{provider}/up");
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let answer = native(&dispatch, "id", action, &runtime).await.unwrap();
    assert_eq!(answer.headers.get("x-id").unwrap(), "fixed");
    assert_eq!(answer.status, 200);
    match (action, answer.body) {
        (Action::Create(_) | Action::Retrieve(_), Reply::Batch(batch)) => {
            assert_eq!(batch.id, "j");
        }
        (Action::Upload(_) | Action::Read(FilesTarget::File(_)), Reply::File(record)) => {
            assert_eq!(record.id, "f");
        }
        (Action::Delete(_), Reply::Deleted(deleted)) => assert!(deleted.deleted),
        (Action::List(_) | Action::Read(FilesTarget::Collection), Reply::List(records)) => {
            assert_eq!(records.first().unwrap().id, "f");
        }
        (Action::Read(FilesTarget::Content(_)), Reply::Bytes(bytes)) => {
            assert_eq!(bytes, b"binary");
        }
        _ => panic!("wrong reply"),
    }
    let sent = server.finish().unwrap();
    assert!(sent.head.contains("Bearer configured-key"));
    assert!(sent.line.starts_with(path), "{}", sent.line);
    if matches!(action, Action::Upload(_)) {
        assert!(sent.head.contains("multipart/form-data"));
        assert!(sent.body.contains("content"));
        assert!(sent.body.contains(if provider == "xai" {
            "user_data"
        } else {
            "ocr"
        }));
    }
    if matches!(action, Action::Create(_)) {
        let body: Object = serde_json::from_str(&sent.body).unwrap();
        assert_eq!(body.get("model").unwrap(), "up");
        assert_eq!(
            body.get("input_files")
                .unwrap()
                .as_array()
                .unwrap()
                .first()
                .unwrap(),
            "f"
        );
    }
    assert!(matches!(
        native(&gateway("codestral"), "id", Action::Upload(&file), &runtime).await,
        Err(NativeError::Unsupported)
    ));
}
