use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::catalog::ModelCatalog;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};

use super::{catalog, client, deployment, header_of};
use crate::embedding_rerank_providers::EmbeddingRerank;
use crate::operation::{EmbeddingOperation, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

const VOYAGE_NAMES: [&str; 3] = ["VOYAGE_API_KEY", "VOYAGE_AI_API_KEY", "VOYAGE_AI_TOKEN"];

fn embedding(model: &str) -> OperationRequest {
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: model.to_owned(),
        request: serde_json::from_str(r#"{"input":"hi"}"#).unwrap(),
    }))
}

// a deployment whose gateway runtime asks the recording reader for the hosted names
fn gateway(
    model: &str,
    api_key: Option<&str>,
    reader: &Arc<RecordingReader>,
    hosted: &[&str],
) -> Deployment {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .unwrap();
    let hosted_keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    let secrets = live_with_reader(Arc::clone(reader), Some(hosted_keys), Arc::default());
    let runtime = RegionalRuntime::new(
        &config,
        &client(),
        Arc::new(ModelCatalog::default()),
        secrets,
    )
    .unwrap();
    let mut deployed = deployment(model, "https://host/v1", api_key);
    deployed.regional = Some(Arc::new(runtime));
    deployed
}

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = Arc::new(RecordingReader::default());
    recording.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    recording
}

// the credentials stage, then prepare, the way prepare_with_secrets runs them
async fn bearer(slug: &str, model: &str, mut deployed: Deployment) -> Option<String> {
    let family = EmbeddingRerank::from_slug(slug).unwrap();
    let request = embedding(model);
    family.credentials(&request, &mut deployed).await.unwrap();
    let prepared = family.prepare(&request, &deployed, &catalog()).unwrap();
    let PreparedRequest::EmbeddingRerank(call) = prepared else {
        panic!("the embedding prepared call");
    };
    header_of(&call, "authorization")
}

#[tokio::test]
async fn voyage_credentials_send_the_manager_key_without_a_deployment_key() {
    let recording = reader(&[("VOYAGE_API_KEY", "vault-voyage-key")]);
    let deployed = gateway("voyage-3", None, &recording, &["VOYAGE_API_KEY"]);
    assert_eq!(
        bearer("voyage", "voyage-3", deployed).await.as_deref(),
        Some("Bearer vault-voyage-key")
    );
}

#[tokio::test]
async fn voyage_credentials_read_the_three_names_in_order() {
    let recording = reader(&[("VOYAGE_AI_TOKEN", "token-key")]);
    let deployed = gateway("voyage-3", None, &recording, &VOYAGE_NAMES);
    assert_eq!(
        bearer("voyage", "voyage-3", deployed).await.as_deref(),
        Some("Bearer token-key")
    );
    assert_eq!(*recording.reads.lock().unwrap(), VOYAGE_NAMES);
}

#[tokio::test]
async fn voyage_credentials_read_nothing_for_a_deployment_key() {
    let recording = reader(&[("VOYAGE_API_KEY", "vault-voyage-key")]);
    let deployed = gateway("voyage-3", Some("own-key"), &recording, &VOYAGE_NAMES);
    assert_eq!(
        bearer("voyage", "voyage-3", deployed).await.as_deref(),
        Some("Bearer own-key")
    );
    assert!(recording.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn voyage_credentials_read_nothing_for_jina_ai() {
    let recording = reader(&[("VOYAGE_API_KEY", "vault-voyage-key")]);
    let mut deployed = gateway("jina-embeddings-v3", None, &recording, &VOYAGE_NAMES);
    let family = EmbeddingRerank::from_slug("jina_ai").unwrap();
    family
        .credentials(&embedding("jina-embeddings-v3"), &mut deployed)
        .await
        .unwrap();
    assert!(deployed.api_key.is_none());
    assert!(recording.reads.lock().unwrap().is_empty());
}
