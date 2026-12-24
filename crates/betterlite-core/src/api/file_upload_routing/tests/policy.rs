#![cfg(test)]

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Mutex;

use rstest::rstest;

use crate::api::file_upload_routing::error::UploadPolicyError;
use crate::api::file_upload_routing::executed::{
    ExecutedProbe, ExecutedSelection, executed_batch_input_model,
};
use crate::api::file_upload_routing::passthrough::{
    PassthroughUpload, validate_passthrough_upload,
};

use super::support::{Fail, Grants, Probe, Resolution, Router, locked, object, principal};

const VERTEX: &str = r#"{"custom_llm_provider":"vertex_ai","model":"vertex_ai/gemini"}"#;
const OPENAI: &str = r#"{"custom_llm_provider":"openai","model":"gpt-4o"}"#;
const VLLM: &str = r#"{"custom_llm_provider":"hosted_vllm","model":"hosted_vllm/llama","api_base":"http://vllm.test/v1"}"#;

fn refusal<Source, Grant>(
    error: UploadPolicyError<Source, Grant>,
) -> (String, Option<String>, String)
where
    Source: std::error::Error + 'static,
    Grant: std::error::Error + 'static,
{
    let UploadPolicyError::Proxy(exception) = error else {
        panic!("the policy refuses with a ProxyException");
    };
    assert_eq!(
        (exception.error_type.as_str(), exception.code.as_str()),
        ("invalid_request_error", "400")
    );
    (
        exception.message.clone(),
        exception.param.clone(),
        exception.code.clone(),
    )
}

fn passthrough<'request>(
    purpose: &'request str,
    targets: &'request [String],
    model: Option<&'request str>,
    storage: Option<&'request str>,
) -> PassthroughUpload<'request> {
    PassthroughUpload {
        purpose,
        target_model_names: targets,
        model,
        target_storage: storage,
        team_id: None,
    }
}

#[rstest]
#[case::purpose_first(
    "assistants",
    Some("azure_storage"),
    "passthrough",
    "`passthrough` uploads the file bytes unchanged for a native Vertex batch, so purpose must be 'batch', got 'assistants'."
)]
#[case::storage_second(
    "batch",
    Some("azure_storage"),
    "target_storage",
    "`passthrough` writes the native batch file to the Vertex AI deployment's GCS bucket, so it cannot be combined with target_storage='azure_storage'."
)]
#[case::default_storage_is_no_storage(
    "batch",
    Some("default"),
    "target_model_names",
    "`passthrough` needs the Vertex AI deployment that will run the batch, since native rows carry no model: pass `target_model_names` or `model`."
)]
#[case::empty_storage_is_no_storage(
    "batch",
    Some(""),
    "target_model_names",
    "`passthrough` needs the Vertex AI deployment that will run the batch, since native rows carry no model: pass `target_model_names` or `model`."
)]
fn passthrough_checks_purpose_then_storage_then_names(
    #[case] purpose: &str,
    #[case] storage: Option<&str>,
    #[case] param: &str,
    #[case] message: &str,
) {
    let router = Router::default();
    let error =
        validate_passthrough_upload(&passthrough(purpose, &[], Some(""), storage), Some(&router))
            .unwrap_err();
    let (text, named, _) = refusal::<Fail, Infallible>(error);
    assert_eq!((text.as_str(), named.as_deref()), (message, Some(param)));
}

#[rstest]
#[case::model_names_model(&[], Some("m"), "model")]
#[case::target_names_targets(&["m"], None, "target_model_names")]
fn a_deployment_that_is_not_vertex_is_named(
    #[case] targets: &[&str],
    #[case] model: Option<&str>,
    #[case] param: &str,
) {
    let router = Router::with(&[("m", OPENAI)]);
    let names: Vec<String> = targets.iter().map(|name| (*name).to_owned()).collect();
    let error =
        validate_passthrough_upload(&passthrough("batch", &names, model, None), Some(&router))
            .unwrap_err();
    let (text, named, _) = refusal::<Fail, Infallible>(error);
    assert_eq!(
        text,
        "`passthrough` is only supported for Vertex AI deployments; 'm' does not resolve to vertex_ai deployments only."
    );
    assert_eq!(named.as_deref(), Some(param));
}

#[test]
fn every_deployment_with_an_id_must_be_vertex() {
    let mut router = Router::with(&[("m", VERTEX), ("d1", VERTEX), ("d2", OPENAI)]);
    router.lists.insert(
        "m".to_owned(),
        vec![
            object(r#"{"id":"d1"}"#),
            object("{}"),
            object(r#"{"id":"d2"}"#),
        ],
    );
    let names = vec!["m".to_owned()];
    assert!(
        validate_passthrough_upload(&passthrough("batch", &names, None, None), Some(&router))
            .is_err()
    );
    assert_eq!(
        router.reads(),
        ["credentials m", "credentials d1", "credentials d2"]
    );
}

#[rstest]
#[case::ids_all_vertex(vec![r#"{"id":"d1"}"#, "{}"])]
#[case::empty_list(Vec::new())]
fn a_vertex_name_with_vertex_deployments_passes(#[case] rows: Vec<&str>) {
    let mut router = Router::with(&[("m", VERTEX), ("d1", VERTEX)]);
    router
        .lists
        .insert("m".to_owned(), rows.into_iter().map(object).collect());
    let names = vec!["m".to_owned()];
    assert!(
        validate_passthrough_upload(
            &passthrough("batch", &names, Some("m"), Some("default")),
            Some(&router)
        )
        .is_ok()
    );
}

#[test]
fn no_router_resolves_nothing_to_vertex() {
    let error =
        validate_passthrough_upload::<Router>(&passthrough("batch", &[], Some("m"), None), None)
            .unwrap_err();
    assert_eq!(
        refusal::<Fail, Infallible>(error).1.as_deref(),
        Some("model")
    );
}

struct Selection {
    router: Router,
    grants: Grants,
    probe: Probe,
    resolution: Resolution,
}

impl Selection {
    fn new(credentials: &[(&str, &str)], answers: &[bool]) -> Self {
        Self {
            router: Router::with(credentials),
            grants: Grants::default(),
            probe: Probe {
                answers: Mutex::new(answers.iter().copied().collect::<VecDeque<bool>>()),
                seen: Mutex::new(Vec::new()),
            },
            resolution: Resolution::new(),
        }
    }

    async fn select(
        &self,
        purpose: &str,
        model: Option<&str>,
        targets: &[&str],
        storage: Option<&str>,
    ) -> Result<Option<String>, UploadPolicyError<Fail, Fail>> {
        let names: Vec<String> = targets.iter().map(|name| (*name).to_owned()).collect();
        let identity = principal();
        let context = self.resolution.context();
        let probe = ExecutedProbe {
            probe: &self.probe,
            context: &context,
        };
        let selection = ExecutedSelection {
            purpose,
            model,
            target_model_names: &names,
            principal: &identity,
            team_id: None,
            explicit_storage: storage,
        };
        executed_batch_input_model(Some(&self.router), &self.grants, probe, &selection).await
    }
}

#[tokio::test]
async fn no_router_selects_nothing() {
    let selection = Selection::new(&[("m", VLLM)], &[true]);
    let (identity, context) = (principal(), selection.resolution.context());
    let probe = ExecutedProbe {
        probe: &selection.probe,
        context: &context,
    };
    let request = ExecutedSelection {
        purpose: "batch",
        model: Some("m"),
        target_model_names: &[],
        principal: &identity,
        team_id: None,
        explicit_storage: None,
    };
    let selected =
        executed_batch_input_model::<Router, Grants>(None, &selection.grants, probe, &request)
            .await;
    assert_eq!(selected.unwrap(), None);
    assert!(locked(&selection.grants.asked).is_empty());
}

#[tokio::test]
async fn a_single_executed_batch_model_is_selected() {
    let selection = Selection::new(&[("m", VLLM)], &[true]);
    assert_eq!(
        selection
            .select("batch", Some("m"), &["n"], None)
            .await
            .unwrap()
            .as_deref(),
        Some("m")
    );
    assert_eq!(locked(&selection.grants.asked).clone(), ["m"]);
    assert_eq!(
        locked(&selection.probe.seen).clone(),
        ["http://vllm.test/v1"]
    );
}

#[tokio::test]
async fn an_empty_model_still_replaces_the_targets() {
    let selection = Selection::new(&[("m", VLLM)], &[true]);
    assert_eq!(
        selection
            .select("batch", Some(""), &["m"], None)
            .await
            .unwrap(),
        None
    );
    assert!(locked(&selection.probe.seen).is_empty());
}

#[tokio::test]
async fn an_upstream_with_a_files_api_is_not_executed() {
    let selection = Selection::new(&[("m", VLLM)], &[false]);
    assert_eq!(
        selection
            .select("assistants", Some("m"), &[], None)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn explicit_storage_is_authorized_and_then_skips_the_probe() {
    let mut selection = Selection::new(&[("m", VLLM)], &[true]);
    selection.grants.denied.push("m".to_owned());
    let denied = selection
        .select("batch", Some("m"), &[], Some("azure_storage"))
        .await
        .unwrap_err();
    assert!(matches!(denied, UploadPolicyError::Unauthorized(Fail)));
    selection.grants.denied.clear();
    assert_eq!(
        selection
            .select("batch", Some("m"), &[], Some("azure_storage"))
            .await
            .unwrap(),
        None
    );
    assert!(locked(&selection.probe.seen).is_empty());
}

#[tokio::test]
async fn an_executed_model_needs_purpose_batch() {
    let selection = Selection::new(&[("m", VLLM)], &[true]);
    let error = selection
        .select("assistants", Some("m"), &[], None)
        .await
        .unwrap_err();
    let (message, param, _) = refusal(error);
    assert_eq!(
        message,
        "The server behind m has no Files API, so LiteLLM keeps only batch input files for it and runs the batch itself: upload with purpose=batch; got purpose=assistants"
    );
    assert_eq!(param.as_deref(), Some("purpose"));
}

#[tokio::test]
async fn an_executed_model_cannot_share_its_input_file() {
    let selection = Selection::new(&[("m", VLLM), ("n", OPENAI)], &[true]);
    let error = selection
        .select("batch", None, &["m", "n"], None)
        .await
        .unwrap_err();
    let (message, param, _) = refusal(error);
    assert_eq!(
        message,
        "LiteLLM runs batches for m itself and keeps their input files, so a batch input file can target only that one model; got target_model_names=m, n"
    );
    assert_eq!(param.as_deref(), Some("target_model_names"));
    assert_eq!(locked(&selection.grants.asked).clone(), ["m"]);
}
