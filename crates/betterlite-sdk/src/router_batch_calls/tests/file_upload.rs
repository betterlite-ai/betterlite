#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{ALL_CALLS, Fakes, Prepared, fakes, json, request};
use super::{probe, tallies};
use crate::call_files::CallFile;
use crate::call_files::wire::{file_json, wire_file};
use crate::call_setup::RequestMap;
use crate::router_batch_calls::BatchCall;
use crate::router_call_contract::GenericOutcome;

const AZURE: &str = r#"{"model":"azure/gpt-batch"}"#;
const OPENAI: &str = r#"{"model":"openai/gpt-4o-mini"}"#;
const ROWS: &str = "{\"custom_id\":\"1\",\"body\":{\"model\":\"public\"}}\n{\"custom_id\":\"2\",\"body\":{\"model\":\"public\"}}";

fn upload(content: &str) -> Json {
    file_json(CallFile {
        name: String::from("rows.jsonl"),
        content_type: Some(String::from("text/plain")),
        bytes: content.as_bytes().to_vec(),
    })
    .unwrap()
}

// Two healthy deployments whose uploads answer file-a and file-b.
fn two_deployments(failing: Option<&str>) -> Arc<Fakes> {
    let mut setup = fakes(
        &[(AZURE, r#"{"id":"dep-a"}"#), (OPENAI, r#"{"id":"dep-b"}"#)],
        None,
    );
    let first = json(r#"{"id":"file-a","object":"file"}"#);
    let second = json(r#"{"id":"file-b","object":"file"}"#);
    setup.pages.insert(String::from("azure/gpt-batch"), first);
    setup
        .pages
        .insert(String::from("openai/gpt-4o-mini"), second);
    setup.failing.extend(failing.map(String::from));
    Arc::new(setup)
}

// two_deployments with the first upload answering `first`.
fn first_answers(first: &str) -> Arc<Fakes> {
    let mut scenario = two_deployments(None);
    let setup = Arc::get_mut(&mut scenario).unwrap();
    setup
        .pages
        .insert(String::from("azure/gpt-batch"), json(first));
    scenario
}

fn with_file(fields: &str, file: Json) -> RequestMap {
    let mut given = request(fields);
    given.insert(String::from("file"), file);
    given
}

// Each provider call's arguments by the deployment model it went to.
fn sent_by_model(scenario: &Fakes) -> BTreeMap<String, RequestMap> {
    scenario
        .sent()
        .into_iter()
        .map(|(call_type, args)| {
            assert_eq!(call_type, "acreate_file");
            let Some(Json::Text(model)) = args.get("model") else {
                panic!("the upload has no deployment model");
            };
            (model.clone(), args)
        })
        .collect()
}

fn row_models(args: &RequestMap) -> (String, Vec<Json>) {
    let Some(Json::Object(wire)) = args.get("file") else {
        panic!("the upload has no file wire");
    };
    let file = wire_file(wire).unwrap();
    let rows = String::from_utf8(file.bytes).unwrap();
    let models = rows.lines().map(|line| body_model(json(line))).collect();
    (file.name, models)
}

fn body_model(row: Json) -> Json {
    let Json::Object(fields) = row else {
        panic!("a JSONL row is not an object");
    };
    let Some(Json::Object(body)) = fields.get("body") else {
        panic!("a JSONL row has no body");
    };
    body.get("model").cloned().unwrap()
}

#[tokio::test]
async fn file_uploads_to_every_healthy_deployment_with_its_own_model_in_the_jsonl() {
    let scenario = two_deployments(None);
    let calls = scenario.calls(&ALL_CALLS);
    let given = with_file(r#"{"purpose":"batch"}"#, upload(ROWS));
    calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .unwrap();
    let sent = sent_by_model(&scenario);
    let azure = &sent["azure/gpt-batch"];
    let openai = &sent["openai/gpt-4o-mini"];
    let rewritten = String::from("modified_file.jsonl");
    let gpt_batch = vec![json(r#""gpt-batch""#); 2];
    assert_eq!(row_models(azure), (rewritten.clone(), gpt_batch));
    let mini = vec![json(r#""gpt-4o-mini""#); 2];
    assert_eq!(row_models(openai), (rewritten, mini));
    let Some(Json::Object(wire)) = azure.get("file") else {
        panic!("the upload has no file wire");
    };
    assert_eq!(
        wire.get("content_type"),
        Some(&json(r#""application/jsonl""#))
    );
    assert_eq!(azure.get("custom_llm_provider"), Some(&json(r#""azure""#)));
    assert_eq!(
        openai.get("custom_llm_provider"),
        Some(&json(r#""openai""#))
    );
    assert_eq!(azure.get("caching"), Some(&Json::Bool(true)));
    assert_eq!(azure.get("model_info"), Some(&json(r#"{"id":"dep-a"}"#)));
    assert_eq!(openai.get("model_info"), Some(&json(r#"{"id":"dep-b"}"#)));
}

#[tokio::test]
async fn file_answer_maps_every_deployment_id_to_its_file_id() {
    let scenario = two_deployments(None);
    let calls = scenario.calls(&ALL_CALLS);
    let given = with_file(r#"{"purpose":"batch"}"#, upload(ROWS));
    let answer = calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .unwrap();
    let GenericOutcome::Json(body) = answer else {
        panic!("expected a JSON file object");
    };
    let wanted = json(
        r#"{"id":"file-a","object":"file","_hidden_params":{"model_file_id_mapping":{"dep-a":"file-a","dep-b":"file-b"}}}"#,
    );
    assert_eq!(body, wanted);
}

#[tokio::test]
async fn file_answer_with_null_hidden_params_still_carries_the_mapping() {
    let scenario = first_answers(r#"{"id":"file-a","object":"file","_hidden_params":null}"#);
    let calls = scenario.calls(&ALL_CALLS);
    let given = with_file(r#"{"purpose":"batch"}"#, upload(ROWS));
    let answer = calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .unwrap();
    let GenericOutcome::Json(body) = answer else {
        panic!("expected a JSON file object");
    };
    let wanted = json(
        r#"{"id":"file-a","object":"file","_hidden_params":{"model_file_id_mapping":{"dep-a":"file-a","dep-b":"file-b"}}}"#,
    );
    assert_eq!(body, wanted);
}

#[tokio::test]
async fn file_answer_whose_hidden_params_is_not_an_object_fails() {
    let scenario = first_answers(r#"{"id":"file-a","object":"file","_hidden_params":"flat"}"#);
    let calls = scenario.calls(&ALL_CALLS);
    let given = with_file(r#"{"purpose":"batch"}"#, upload(ROWS));
    let error = calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        "the _hidden_params argument is not an object"
    );
}

#[tokio::test]
async fn file_walk_uses_the_files_names_and_counts_every_deployment() {
    let scenario = two_deployments(None);
    let calls = scenario.calls(&ALL_CALLS);
    let given = with_file(
        r#"{"purpose":"batch","specific_deployment":false}"#,
        upload(ROWS),
    );
    calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .unwrap();
    let prepared = Prepared {
        model: String::from("jobs"),
        metadata_key: String::from("metadata"),
        original_function: json(r#""_acreate_file""#),
    };
    assert_eq!(*scenario.prepared.lock().unwrap(), [prepared]);
    let updates = scenario.updates.lock().unwrap().clone();
    assert_eq!(
        updates,
        [String::from("acreate_file"), String::from("acreate_file")]
    );
    let probes = scenario.probes.lock().unwrap().clone();
    assert_eq!(probes, [probe("files-api-fake-text")]);
    let wanted = tallies(&[
        ("azure/gpt-batch", 1_u64, 1_u64, 0_u64),
        ("openai/gpt-4o-mini", 1_u64, 1_u64, 0_u64),
    ]);
    assert_eq!(scenario.counts(), wanted);
    assert!(
        sent_by_model(&scenario)
            .values()
            .all(|args| !args.contains_key("specific_deployment"))
    );
}

#[rstest]
#[case::other_purpose(r#"{"purpose":"assistants"}"#)]
#[case::passthrough(r#"{"purpose":"batch","passthrough":true}"#)]
#[tokio::test]
async fn file_keeps_the_jsonl_unless_a_batch_upload_may_be_rewritten(#[case] fields: &str) {
    let scenario = two_deployments(None);
    let calls = scenario.calls(&ALL_CALLS);
    calls
        .batch_call(BatchCall::File, "jobs", with_file(fields, upload(ROWS)))
        .await
        .unwrap();
    let sent = sent_by_model(&scenario);
    assert_eq!(sent.len(), 2);
    assert!(
        sent.values()
            .all(|args| args.get("file") == Some(&upload(ROWS)))
    );
}

#[rstest]
#[case::no_file(request(r#"{"purpose":"batch"}"#))]
#[case::empty_purpose(with_file(r#"{"purpose":""}"#, upload(ROWS)))]
#[case::null_file(request(r#"{"purpose":"batch","file":null}"#))]
#[tokio::test]
async fn file_without_a_file_or_purpose_fails_after_total_calls(#[case] given: RequestMap) {
    let scenario = two_deployments(None);
    let calls = scenario.calls(&ALL_CALLS);
    let error = calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        "file and file_purpose are required for create_file"
    );
    assert!(scenario.sent().is_empty());
    let wanted = tallies(&[
        ("azure/gpt-batch", 1_u64, 0_u64, 0_u64),
        ("jobs", 0_u64, 0_u64, 1_u64),
        ("openai/gpt-4o-mini", 1_u64, 0_u64, 0_u64),
    ]);
    assert_eq!(scenario.counts(), wanted);
}

#[tokio::test]
async fn file_with_no_healthy_deployments_fails_and_counts_the_group() {
    let scenario = Arc::new(fakes(&[], None));
    let calls = scenario.calls(&ALL_CALLS);
    let given = with_file(r#"{"purpose":"batch"}"#, upload(ROWS));
    let error = calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "No healthy deployments found.");
    assert_eq!(scenario.counts(), tallies(&[("jobs", 0_u64, 0_u64, 1_u64)]));
}

#[tokio::test]
async fn file_one_failed_upload_fails_the_call_once_every_upload_ends() {
    let scenario = two_deployments(Some("azure/gpt-batch"));
    let calls = scenario.calls(&ALL_CALLS);
    let given = with_file(r#"{"purpose":"batch"}"#, upload(ROWS));
    let error = calls
        .batch_call(BatchCall::File, "jobs", given)
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "provider refused the call");
    let wanted = tallies(&[
        ("azure/gpt-batch", 1_u64, 0_u64, 0_u64),
        ("jobs", 0_u64, 0_u64, 1_u64),
        ("openai/gpt-4o-mini", 1_u64, 1_u64, 0_u64),
    ]);
    assert_eq!(scenario.counts(), wanted);
}

#[tokio::test]
async fn file_to_litellm_proxy_names_the_target_model_and_copies_the_gcs_bucket() {
    let params = r#"{"model":"litellm_proxy/remote-model","gcs_bucket_name":"bucket-1"}"#;
    let scenario = Arc::new(fakes(&[(params, r#"{"id":"dep-p"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    let fields = r#"{"purpose":"assistants","extra_body":{"keep":1}}"#;
    calls
        .batch_call(BatchCall::File, "jobs", with_file(fields, upload(ROWS)))
        .await
        .unwrap();
    let sent = sent_by_model(&scenario);
    let args = &sent["litellm_proxy/remote-model"];
    let body = json(r#"{"keep":1,"target_model_names":"remote-model"}"#);
    assert_eq!(args.get("extra_body"), Some(&body));
    let metadata = json(r#"{"gcs_bucket_name":"bucket-1"}"#);
    assert_eq!(args.get("litellm_metadata"), Some(&metadata));
    assert_eq!(
        args.get("custom_llm_provider"),
        Some(&json(r#""litellm_proxy""#))
    );
}
