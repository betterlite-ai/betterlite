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
