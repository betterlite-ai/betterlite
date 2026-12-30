#![cfg(test)]

mod file_upload;
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_records::BatchRecords;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use tokio::runtime::Handle;

use self::support::{ALL_CALLS, Fakes, Prepared, fakes, json, request};
use super::{BatchCall, BatchCallPorts, RouterBatchCalls};
use crate::call_setup::RequestMap;
use crate::router_batch_create::tests::Unused;
use crate::router_batch_retrieve::BatchRetrieveError;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome};
use crate::router_completion::tests::{NoMetadata, TestLookup};
use crate::router_completion::types::CallCounts;
use crate::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use crate::router_generic::RouterGenericParts;
use crate::silent_experiment::SilentExperiments;

const CANCEL_PARAMS: &str =
    r#"{"model":"azure/batch","api_key":"stale","litellm_credential_name":"shared"}"#;
const PLAIN_PARAMS: &str = r#"{"model":"openai/store","api_key":"key"}"#;

// The batch calls over these fakes, with an executor for each name.
impl Fakes {
    fn calls(self: &Arc<Self>, names: &[&str]) -> RouterBatchCalls {
        let executors = names
            .iter()
            .map(|name| {
                let executor: Arc<dyn GenericCallExecutor> = Arc::<Self>::clone(self);
                (String::from(*name), executor)
            })
            .collect();
        let ports = BatchCallPorts {
            models: Arc::<Self>::clone(self),
            healthy: Arc::<Self>::clone(self),
            credentials: Arc::<Self>::clone(self),
            llm_providers: Arc::<Self>::clone(self),
            records: BatchRecords {
                limits: ApiLimits::default(),
            },
        };
        let completion = RouterCompletion {
            parts: Arc::new(self.parts()),
            settings: Arc::new(settings()),
            counters: Arc::clone(&self.counters),
        };
        let generic = RouterGenericParts {
            completion,
            fallbacks: Arc::<Self>::clone(self),
            deployments: Arc::<Self>::clone(self),
            providers: Arc::<Self>::clone(self),
            endpoints: Arc::new(Unused),
            controls: Arc::new(Unused),
            refusal: Arc::new(Unused),
            messages: Arc::new(Unused),
            entry: Arc::new(Unused),
        };
        RouterBatchCalls::new(generic, ports, executors).unwrap()
    }

    fn counts(&self) -> BTreeMap<String, CallCounts> {
        self.counters.lock().unwrap().clone()
    }

    fn sent(&self) -> Vec<(String, RequestMap)> {
        self.calls.lock().unwrap().clone()
    }

    fn parts(self: &Arc<Self>) -> RouterCompletionParts {
        let routing = Arc::clone(self);
        let clients = Arc::clone(self);
        RouterCompletionParts {
            routing,
            clients,
            api_base: Arc::new(TestLookup),
            stamps: Arc::new(Unused),
            fallbacks: Arc::new(Unused),
            helpers: Arc::new(Unused),
            streams: Arc::new(Unused),
            reasoning: Arc::new(Unused),
            compaction: Arc::new(Unused),
            scheduler: Arc::new(Unused),
            metrics: Arc::new(Unused),
            prompts: Arc::new(Unused),
            silent: SilentExperiments {
                runtime: Handle::current(),
            },
            clock: Arc::new(Unused),
            metadata: Arc::new(NoMetadata),
            bridge: Arc::new(Unused),
            async_target: Arc::new(Unused),
            sync_target: Arc::new(Unused),
        }
    }
}

// cache_responses on, so every call shows the caching flag it passes on.
fn settings() -> RouterSettings {
    RouterSettings {
        cache_responses: true,
        default_priority: None,
        default_litellm_params: JsonObject::new(),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        expose_router_debug_in_errors: false,
    }
}

fn tallies(entries: &[(&str, u64, u64, u64)]) -> BTreeMap<String, CallCounts> {
    entries
        .iter()
        .map(|&(model, total, success, fail)| {
            let tally = CallCounts {
                total,
                success,
                fail,
            };
            (String::from(model), tally)
        })
        .collect()
}

fn answer_id(outcome: Result<GenericOutcome, GenericError>) -> Json {
    let Ok(GenericOutcome::Json(Json::Object(fields))) = outcome else {
        panic!("expected a JSON object answer");
    };
    fields.get("id").cloned().unwrap()
}

fn probe(content: &str) -> Json {
    json(&format!(r#"[{{"role":"user","content":"{content}"}}]"#))
}

fn only_call(sent: &[(String, RequestMap)]) -> (&str, &RequestMap) {
    let [(call_type, args)] = sent else {
        panic!("expected one provider call, got {}", sent.len());
    };
    (call_type.as_str(), args)
}

#[tokio::test]
async fn batch_cancel_merges_the_deployment_credentials() {
    let credentials = r#"{"api_key":"fresh","model":"azure/batch","custom_llm_provider":"azure"}"#;
    let scenario = Arc::new(fakes(
        &[(CANCEL_PARAMS, r#"{"id":"dep-1"}"#)],
        Some(credentials),
    ));
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls
        .batch_call(
            BatchCall::Cancel,
            "jobs",
            request(r#"{"batch_id":"batch-1"}"#),
        )
        .await;
    assert_eq!(answer_id(answer), json(r#""batch-1""#));
    assert_eq!(*scenario.lookups.lock().unwrap(), [String::from("dep-1")]);
    let sent = scenario.sent();
    let (call_type, args) = only_call(&sent);
    assert_eq!(call_type, "acancel_batch");
    assert_eq!(args.get("api_key"), Some(&json(r#""fresh""#)));
    assert_eq!(args.get("custom_llm_provider"), Some(&json(r#""azure""#)));
    assert_eq!(args.get("caching"), Some(&Json::Bool(true)));
    assert_eq!(args.get("batch_id"), Some(&json(r#""batch-1""#)));
    assert!(!args.contains_key("litellm_credential_name"));
    assert!(!args.contains_key("client"));
    let wanted = tallies(&[("azure/batch", 1_u64, 1_u64, 0_u64)]);
    assert_eq!(scenario.counts(), wanted);
}

#[tokio::test]
async fn batch_cancel_runs_the_walk_with_its_own_names() {
    let scenario = Arc::new(fakes(&[(CANCEL_PARAMS, r#"{"id":"dep-1"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    calls
        .batch_call(BatchCall::Cancel, "jobs", request("{}"))
        .await
        .unwrap();
    let prepared = Prepared {
        model: String::from("jobs"),
        metadata_key: String::from("litellm_metadata"),
        original_function: json(r#""_acancel_batch""#),
    };
    assert_eq!(*scenario.prepared.lock().unwrap(), [prepared]);
    let updates = scenario.updates.lock().unwrap().clone();
    assert_eq!(updates, [String::from("_acancel_batch")]);
    let probes = scenario.probes.lock().unwrap().clone();
    assert_eq!(probes, [probe("batch-api-fake-text")]);
}

#[rstest]
#[case::deployment_id(r#"{"id":"dep-1"}"#, "dep-1")]
#[case::no_id("{}", "jobs")]
#[case::empty_id(r#"{"id":""}"#, "jobs")]
#[case::null_id(r#"{"id":null}"#, "jobs")]
#[tokio::test]
async fn batch_cancel_looks_up_the_id_or_the_group(#[case] info: &str, #[case] wanted: &str) {
    let scenario = Arc::new(fakes(&[(CANCEL_PARAMS, info)], None));
    let calls = scenario.calls(&ALL_CALLS);
    calls
        .batch_call(BatchCall::Cancel, "jobs", request("{}"))
        .await
        .unwrap();
    assert_eq!(*scenario.lookups.lock().unwrap(), [String::from(wanted)]);
}

#[tokio::test]
async fn batch_cancel_without_credentials_keeps_the_params() {
    let scenario = Arc::new(fakes(&[(CANCEL_PARAMS, r#"{"id":"dep-1"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    calls
        .batch_call(BatchCall::Cancel, "jobs", request("{}"))
        .await
        .unwrap();
    let sent = scenario.sent();
    let (_, args) = only_call(&sent);
    assert_eq!(args.get("api_key"), Some(&json(r#""stale""#)));
    assert_eq!(
        args.get("custom_llm_provider"),
        Some(&json(r#""inferred""#))
    );
    assert!(!args.contains_key("litellm_credential_name"));
}

#[tokio::test]
async fn batch_cancel_failure_counts_the_group_and_stamps_the_deployment() {
    let mut setup = fakes(&[(CANCEL_PARAMS, r#"{"id":"dep-1"}"#)], None);
    setup.failing.insert(String::from("azure/batch"));
    let scenario = Arc::new(setup);
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls
        .batch_call(BatchCall::Cancel, "jobs", request("{}"))
        .await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("expected a failed cancel");
    };
    assert_eq!(failure.retry_skip_deployment_id.as_deref(), Some("dep-1"));
    let wanted = tallies(&[
        ("azure/batch", 1_u64, 0_u64, 0_u64),
        ("jobs", 0_u64, 0_u64, 1_u64),
    ]);
    assert_eq!(scenario.counts(), wanted);
}

#[tokio::test]
async fn batch_cancel_leaves_a_create_credential_name_alone() {
    let scenario = Arc::new(fakes(&[(CANCEL_PARAMS, r#"{"id":"dep-1"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    calls
        .batch_call(BatchCall::Create, "jobs", request("{}"))
        .await
        .unwrap();
    let sent = scenario.sent();
    let (_, args) = only_call(&sent);
    assert_eq!(
        args.get("litellm_credential_name"),
        Some(&json(r#""shared""#))
    );
    assert!(scenario.lookups.lock().unwrap().is_empty());
}

const PAGE_ONE: &str = r#"{"data":[{"id":"a"}],"first_id":"a","last_id":"a","has_more":false}"#;
const PAGE_THREE: &str = r#"{"data":[{"id":"c"}],"first_id":"c","last_id":"c","has_more":true}"#;

fn list_fakes(pages: &[(&str, &str)]) -> Arc<Fakes> {
    let params: Vec<String> = pages
        .iter()
        .map(|(model, _)| format!(r#"{{"model":"{model}"}}"#))
        .collect();
    let rows: Vec<(&str, &str)> = params.iter().map(|text| (text.as_str(), "{}")).collect();
    let mut setup = fakes(&rows, None);
    for (model, page) in pages {
        if page.is_empty() {
            setup.failing.insert(String::from(*model));
        } else {
            setup.pages.insert(String::from(*model), json(page));
        }
    }
    Arc::new(setup)
}

#[tokio::test]
async fn batch_list_merges_the_pages_in_deployment_order() {
    let scenario = list_fakes(&[("one", PAGE_ONE), ("two", ""), ("three", PAGE_THREE)]);
    let calls = scenario.calls(&ALL_CALLS);
    let merged = calls.alist_batches("jobs", &request("{}")).await.unwrap();
    let wanted = json(
        r#"{"object":"list","data":[{"id":"a"},{"id":"c"}],"first_id":"a","last_id":"c","has_more":true}"#,
    );
    assert_eq!(merged, wanted);
}

#[tokio::test]
async fn batch_list_takes_last_id_from_the_last_page_even_when_null() {
    let late = r#"{"data":[],"first_id":null,"last_id":null,"has_more":false}"#;
    let scenario = list_fakes(&[("one", PAGE_ONE), ("two", late)]);
    let calls = scenario.calls(&ALL_CALLS);
    let merged = calls.alist_batches("jobs", &request("{}")).await.unwrap();
    let wanted = json(
        r#"{"object":"list","data":[{"id":"a"}],"first_id":"a","last_id":null,"has_more":false}"#,
    );
    assert_eq!(merged, wanted);
}

#[tokio::test]
async fn batch_list_takes_first_id_once_a_page_has_one() {
    let early = r#"{"data":[],"has_more":false}"#;
    let scenario = list_fakes(&[("one", early), ("two", PAGE_THREE)]);
    let calls = scenario.calls(&ALL_CALLS);
    let merged = calls.alist_batches("jobs", &request("{}")).await.unwrap();
    let wanted = json(
        r#"{"object":"list","data":[{"id":"c"}],"first_id":"c","last_id":"c","has_more":true}"#,
    );
    assert_eq!(merged, wanted);
}

#[tokio::test]
async fn batch_list_with_no_deployments_answers_an_empty_list() {
    let scenario = list_fakes(&[]);
    let calls = scenario.calls(&ALL_CALLS);
    let merged = calls.alist_batches("jobs", &request("{}")).await.unwrap();
    let wanted =
        json(r#"{"object":"list","data":[],"first_id":null,"last_id":null,"has_more":false}"#);
    assert_eq!(merged, wanted);
}

#[tokio::test]
async fn batch_list_sends_the_request_over_the_params() {
    let scenario = Arc::new(fakes(&[(PLAIN_PARAMS, "{}")], None));
    let calls = scenario.calls(&ALL_CALLS);
    let given = request(r#"{"api_key":"caller","limit":2}"#);
    calls.alist_batches("jobs", &given).await.unwrap();
    let sent = scenario.sent();
    let (call_type, args) = only_call(&sent);
    assert_eq!(call_type, "alist_batches");
    let wanted = request(r#"{"model":"openai/store","api_key":"caller","limit":2}"#);
    assert_eq!(args, &wanted);
}

#[tokio::test]
async fn batch_forward_create_reaches_the_create_walk() {
    let scenario = Arc::new(fakes(&[(PLAIN_PARAMS, r#"{"id":"dep-1"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls
        .batch_call(BatchCall::Create, "jobs", request("{}"))
        .await;
    assert_eq!(answer_id(answer), json(r#""batch-1""#));
    let sent = scenario.sent();
    assert_eq!(only_call(&sent).0, "acreate_batch");
    let prepared = scenario.prepared.lock().unwrap();
    assert_eq!(
        prepared.first().unwrap().original_function,
        json(r#""_acreate_batch""#)
    );
    let probes = scenario.probes.lock().unwrap().clone();
    assert_eq!(probes, [probe("files-api-fake-text")]);
}

#[tokio::test]
async fn batch_forward_retrieve_reaches_the_retrieve_search() {
    let scenario = Arc::new(fakes(&[(PLAIN_PARAMS, r#"{"id":"dep-1"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    let given = request(r#"{"batch_id":"batch-1"}"#);
    let batch = calls.aretrieve_batch(Some("jobs"), given).await.unwrap();
    assert_eq!(batch, json(r#"{"id":"batch-1"}"#));
    let sent = scenario.sent();
    assert_eq!(only_call(&sent).0, "aretrieve_batch");
    let probes = scenario.probes.lock().unwrap().clone();
    assert_eq!(probes, [probe("retrieve-api-fake-text")]);
}

#[rstest]
#[case::create("acreate_batch")]
#[case::cancel("acancel_batch")]
#[case::list("alist_batches")]
#[case::vector("avector_store_create")]
#[case::file("acreate_file")]
#[tokio::test]
async fn batch_forward_without_an_executor_answers_unknown_call_type(#[case] missing: &str) {
    let scenario = Arc::new(fakes(&[(PLAIN_PARAMS, "{}")], None));
    let listed: Vec<&str> = ALL_CALLS
        .iter()
        .copied()
        .filter(|name| *name != missing)
        .collect();
    let calls = scenario.calls(&listed);
    let given = request("{}");
    let answer = match missing {
        "acreate_batch" => calls
            .batch_call(BatchCall::Create, "jobs", given)
            .await
            .map(|_| ()),
        "acancel_batch" => calls
            .batch_call(BatchCall::Cancel, "jobs", given)
            .await
            .map(|_| ()),
        "alist_batches" => calls.alist_batches("jobs", &given).await.map(|_| ()),
        "acreate_file" => calls
            .batch_call(BatchCall::File, "jobs", given)
            .await
            .map(|_| ()),
        _ => calls
            .avector_store_create(Some("jobs"), given)
            .await
            .map(|_| ()),
    };
    let Err(GenericError::UnknownCallType(name)) = answer else {
        panic!("expected an unknown call type");
    };
    assert_eq!(name, missing);
    assert!(scenario.sent().is_empty());
}

#[tokio::test]
async fn batch_forward_retrieve_without_its_executor_answers_unknown_call_type() {
    let scenario = Arc::new(fakes(&[(PLAIN_PARAMS, "{}")], None));
    let calls = scenario.calls(&["acreate_batch"]);
    let answer = calls.aretrieve_batch(Some("jobs"), request("{}")).await;
    let Err(BatchRetrieveError::Attempt(GenericError::UnknownCallType(name))) = answer else {
        panic!("expected an unknown call type");
    };
    assert_eq!(name, "aretrieve_batch");
}

#[rstest]
#[case::no_provider(r#"{"name":"docs","specific_deployment":true}"#)]
#[case::empty_provider(r#"{"name":"docs","specific_deployment":true,"custom_llm_provider":""}"#)]
#[case::null_provider(r#"{"name":"docs","specific_deployment":true,"custom_llm_provider":null}"#)]
#[tokio::test]
async fn vector_create_routes_by_model(#[case] given: &str) {
    let scenario = Arc::new(fakes(&[(PLAIN_PARAMS, r#"{"id":"dep-1"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls
        .avector_store_create(Some("jobs"), request(given))
        .await;
    assert_eq!(answer_id(answer), json(r#""batch-1""#));
    let sent = scenario.sent();
    let (call_type, args) = only_call(&sent);
    assert_eq!(call_type, "avector_store_create");
    assert_eq!(args.get("name"), Some(&json(r#""docs""#)));
    assert_eq!(
        args.get("custom_llm_provider"),
        Some(&json(r#""inferred""#))
    );
    assert_eq!(args.get("caching"), Some(&Json::Bool(true)));
    assert!(!args.contains_key("specific_deployment"));
    let updates = scenario.updates.lock().unwrap().clone();
    assert_eq!(updates, [String::from("avector_store_create")]);
    let probes = scenario.probes.lock().unwrap().clone();
    assert_eq!(probes, [probe("vector-store-api-fake-text")]);
    assert!(scenario.prepared.lock().unwrap().is_empty());
    let wanted = tallies(&[("openai/store", 1_u64, 1_u64, 0_u64)]);
    assert_eq!(scenario.counts(), wanted);
}

#[tokio::test]
async fn vector_create_failure_counts_the_group_without_a_stamp() {
    let mut setup = fakes(&[(PLAIN_PARAMS, r#"{"id":"dep-1"}"#)], None);
    setup.failing.insert(String::from("openai/store"));
    let scenario = Arc::new(setup);
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls
        .avector_store_create(Some("jobs"), request("{}"))
        .await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("expected a failed vector store create");
    };
    assert_eq!(failure.retry_skip_deployment_id, None);
    let wanted = tallies(&[
        ("openai/store", 1_u64, 0_u64, 0_u64),
        ("jobs", 0_u64, 0_u64, 1_u64),
    ]);
    assert_eq!(scenario.counts(), wanted);
}

#[tokio::test]
async fn vector_create_without_a_deployment_counts_the_group() {
    let scenario = Arc::new(fakes(&[], None));
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls
        .avector_store_create(Some("jobs"), request("{}"))
        .await;
    assert!(matches!(answer, Err(GenericError::Failed(_))));
    assert!(scenario.sent().is_empty());
    assert_eq!(scenario.counts(), tallies(&[("jobs", 0_u64, 0_u64, 1_u64)]));
}

#[rstest]
#[case::given_provider(
    r#"{"name":"docs","custom_llm_provider":"openai","client":{"base_url":"http://client"}}"#,
    r#"{"name":"docs","custom_llm_provider":"openai"}"#
)]
#[case::null_provider(
    r#"{"name":"docs","custom_llm_provider":null,"client":null}"#,
    r#"{"name":"docs"}"#
)]
#[case::empty_provider(r#"{"name":"docs","custom_llm_provider":""}"#, r#"{"name":"docs"}"#)]
#[case::false_provider(r#"{"name":"docs","custom_llm_provider":false}"#, r#"{"name":"docs"}"#)]
#[case::zero_provider(r#"{"name":"docs","custom_llm_provider":0}"#, r#"{"name":"docs"}"#)]
#[case::empty_list_provider(r#"{"name":"docs","custom_llm_provider":[]}"#, r#"{"name":"docs"}"#)]
#[case::empty_object_provider(r#"{"name":"docs","custom_llm_provider":{}}"#, r#"{"name":"docs"}"#)]
#[tokio::test]
async fn vector_create_without_a_model_calls_the_executor_directly(
    #[case] given: &str,
    #[case] wanted: &str,
) {
    let scenario = Arc::new(fakes(&[(PLAIN_PARAMS, r#"{"id":"dep-1"}"#)], None));
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls.avector_store_create(None, request(given)).await;
    assert_eq!(answer_id(answer), json(r#""batch-1""#));
    let sent = scenario.sent();
    let (call_type, args) = only_call(&sent);
    assert_eq!(call_type, "avector_store_create");
    assert_eq!(args, &request(wanted));
    assert!(scenario.probes.lock().unwrap().is_empty());
    assert!(scenario.updates.lock().unwrap().is_empty());
    assert!(scenario.prepared.lock().unwrap().is_empty());
    assert!(scenario.counts().is_empty());
}

#[tokio::test]
async fn vector_create_without_a_model_failure_counts_nothing() {
    let mut setup = fakes(&[(PLAIN_PARAMS, r#"{"id":"dep-1"}"#)], None);
    setup.failing.insert(String::new());
    let scenario = Arc::new(setup);
    let calls = scenario.calls(&ALL_CALLS);
    let answer = calls.avector_store_create(None, request("{}")).await;
    assert!(matches!(answer, Err(GenericError::Failed(_))));
    assert_eq!(scenario.sent().len(), 1);
    assert!(scenario.counts().is_empty());
}
