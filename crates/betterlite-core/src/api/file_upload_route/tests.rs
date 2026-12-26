#![cfg(test)]

use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::files::records::{CreatePurpose, FileCreate, FileUpload, FilesPurpose};
use betterlite_openai::files::{ClientArgs, get_openai_client, select_client};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::Purpose;

#[rstest]
#[case::assistants("assistants", FilesPurpose::Assistants)]
#[case::assistants_output("assistants_output", FilesPurpose::AssistantsOutput)]
#[case::batch("batch", FilesPurpose::Batch)]
#[case::batch_output("batch_output", FilesPurpose::BatchOutput)]
#[case::fine_tune("fine-tune", FilesPurpose::FineTune)]
#[case::fine_tune_results("fine-tune-results", FilesPurpose::FineTuneResults)]
#[case::vision("vision", FilesPurpose::Vision)]
#[case::user_data("user_data", FilesPurpose::UserData)]
#[case::evals("evals", FilesPurpose::Evals)]
#[case::messages("messages", FilesPurpose::Messages)]
fn storage_and_multipart_agree(#[case] name: &str, #[case] expected: FilesPurpose) {
    let checked = Purpose::try_from(name).unwrap();
    let (purpose, extra_body) = checked.sdk_fields();
    let routed = Purpose::from_upload(purpose, extra_body.as_ref()).unwrap();
    assert_eq!(routed.kind, expected);
    assert_eq!(routed.name, name);
    let data = FileCreate {
        file: FileUpload {
            filename: Some("note.txt".to_owned()),
            content_type: Some("text/plain".to_owned()),
            data: b"hello".to_vec(),
        },
        purpose,
        expires_after: None,
        extra_headers: IndexMap::new(),
        extra_body: extra_body.unwrap_or_default(),
        timeout: None,
    };
    let args = ClientArgs {
        api_key: Some(SecretString::from("sk-test")),
        api_base: None,
        timeout: None,
        max_retries: None,
        organization: None,
    };
    let client = select_client(get_openai_client(args, None, true).unwrap(), true).unwrap();
    let request = client.create_request(&data, "boundary".to_owned()).unwrap();
    let RequestBody::Multipart { parts, .. } = request.body else {
        panic!("upload requires multipart");
    };
    let purposes: Vec<_> = parts
        .iter()
        .filter(|part| part.name == "purpose")
        .map(|part| part.data.as_slice())
        .collect();
    assert_eq!(purposes, [name.as_bytes()]);
}

#[test]
fn rejects_unknown_purpose() {
    let error = Purpose::try_from("unknown").unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.param.as_deref(), Some("purpose"));
    assert_eq!(
        error.message,
        "Invalid purpose: unknown. Must be one of: ('assistants', 'assistants_output', 'batch', 'batch_output', 'fine-tune', 'fine-tune-results', 'vision', 'user_data', 'evals', 'messages')"
    );
    let fields = IndexMap::from([("purpose".to_owned(), "unknown".to_owned())]);
    assert_eq!(
        Purpose::from_upload(CreatePurpose::Assistants, Some(&fields)).unwrap_err(),
        error
    );
}

use super::batch::{Context, first_model};
use super::validation::Input;
use crate::api::file_batch_guardrails::hook::{
    GuardrailsOnlyPreCall, PreCallInput, RaisedGuardrail,
};
use crate::api::file_batch_guardrails::record_json::text::RecordText;
use crate::api::file_batch_guardrails::record_json::{RecordObject, load_record};
use crate::api::file_upload_options::{FileCreationRequest, RequestBodyRead};
use crate::api::file_upload_routing::scan::ScanGate;
use crate::api::request_body::JsonObject;
use crate::api::request_form::values::{FormParts, UploadFile};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_models::call_helpers::metadata::MetadataSlots;
use std::collections::BTreeMap;
use tokio_util::task::TaskTracker;

struct Sanitizer;

#[derive(Debug)]
enum Never {}
impl RaisedGuardrail for Never {
    fn blocked_content(&self) -> Option<bool> {
        match *self {}
    }
    fn has_cause(&self) -> bool {
        match *self {}
    }
    fn is_intervention(&self) -> bool {
        match *self {}
    }
    fn guardrail_name(&self) -> Option<&str> {
        match *self {}
    }
    fn detail_guardrail_name(&self) -> Option<&str> {
        match *self {}
    }
}
#[async_trait]
impl GuardrailsOnlyPreCall for Sanitizer {
    type Failure = Never;
    async fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<RecordObject, Never> {
        assert!(input.guardrails_only);
        let tag = RecordText::from("tags");
        let metadata = input
            .data
            .get(&RecordText::from("metadata"))
            .unwrap()
            .as_object()
            .unwrap();
        assert!(metadata.contains_key(&tag));
        let mut data = input.data;
        let change = load_record(br#"{"messages":[{"role":"user","content":"safe"}]}"#).unwrap();
        data.extend(change);
        Ok(data)
    }
}

#[tokio::test]
async fn closes_owned_spools() {
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let tasks = TaskTracker::new();
    let context = Context {
        key: &key,
        hook: &Sanitizer,
        tasks: &tasks,
        gate: ScanGate {
            purpose: "batch",
            passthrough: false,
            guarded: true,
        },
    };
    let mut slots: MetadataSlots = serde_json::from_str(
        r#"{"metadata":{"tags":["trusted"]},"litellm_metadata":{"ignored":true}}"#,
    )
    .unwrap();
    let mut file=FileUpload{filename:Some("batch.jsonl".to_owned()),content_type:None,data:br#"{"custom_id":"r2","method":"POST","url":"/v1/chat/completions","body":{"model":"model_a","messages":[]}}"#.to_vec()};
    let owned = context.scan(&mut file, &mut slots).await.unwrap();
    let spools = owned.spools.clone();
    assert_eq!(spools.len(), 2);
    assert!(spools.iter().all(|spool| !spool.is_closed()));
    assert_eq!(owned.report.as_ref().unwrap().modified_records.len(), 1);
    assert_eq!(first_model(&file.data).as_deref(), Some("model_a"));
    assert!(String::from_utf8(file.data).unwrap().contains("safe"));
    drop(owned);
    assert!(spools.iter().all(|spool| spool.is_closed()));
}

struct EmptyBody;
impl RequestBodyRead for EmptyBody {
    fn request_body(&self) -> Option<JsonObject> {
        None
    }
}
#[test]
fn bounded_reads() {
    let headers = BTreeMap::new();
    let parts = FormParts::default();
    let file = UploadFile {
        filename: "data.jsonl".to_owned(),
        content_type: None,
        content: vec![b'x'; 2_000_000],
        size: Some(2_000_000),
    };
    let mut input = Input {
        purpose: "assistants",
        targets: None,
        storage: None,
        request: FileCreationRequest {
            headers: &headers,
            query_params: &headers,
            form_parts: &parts,
            read_body: &EmptyBody,
        },
        upload: &file,
    };
    assert_eq!(input.bounded(None), file.content);
    assert_eq!(input.bounded(Some(0)), file.content);
    assert_eq!(input.bounded(Some(-1)), file.content);
    assert_eq!(input.bounded(Some(1)).len(), 1_048_577);
    input.purpose = "batch";
    assert_eq!(input.bounded(Some(1)), file.content);
}
