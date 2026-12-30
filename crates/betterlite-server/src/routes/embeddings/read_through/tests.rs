#![cfg(test)]

use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router_ports::router_caches::reads::CatalogView;
use rand::{SeedableRng as _, rngs::StdRng};

use super::{installed, pick_pool};
use crate::routes::embeddings::tests as fixtures;
use crate::routes::embeddings::wildcard::candidates;
use crate::state::ServerState;

// Weights, mocks or any other setting would tell the rows apart, so only the model template differs.
const SHARED: &str = "- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: huggingface/org-a/*, api_key: own}}
- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: huggingface/org-b/*, api_key: own}}";

// Unqualifying both templates would leave the same row twice, so each must keep its own registration.
const DECLARED: &str = "- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: '*', custom_llm_provider: azure_ai, api_key: own, api_base: 'http://127.0.0.1:1'}}
- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: 'azure_ai/*', custom_llm_provider: azure_ai, api_key: own, api_base: 'http://127.0.0.1:1'}}";

// The deployment id, the model name the response reports, the adapter and the model it sends.
type Picked = (String, String, &'static str, String);

async fn picks(rows: &str, model: &str) -> [Picked; 2] {
    let state = fixtures::installed(rows, rows);
    let router = state.shared.router.get().unwrap();
    let (view, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    let catalog: CatalogView<'_> = (&router, &view, &indexes);
    let lookup = LookupRequest {
        model,
        specific_deployment: false,
        authority: Authority::default(),
    };
    let (found, source) = candidates(catalog, &lookup, &state).unwrap();
    let pool = found.candidates.deployments();
    assert_eq!(pool.len(), 2);
    let server: &ServerState = &state;
    let random = &server.executor.random;
    let pick = async |index: usize| {
        // Replay the seeded draw that lands on this position of the pool both rows share.
        let seed = (0_u64..100)
            .find(|candidate| {
                *random.lock().unwrap() = StdRng::seed_from_u64(*candidate);
                pick_pool(&server.executor, None, pool) == Some(index)
            })
            .unwrap();
        *random.lock().unwrap() = StdRng::seed_from_u64(seed);
        let context = (server, None, &source);
        let picked = installed(context, (&found, pool, lookup), catalog).await;
        let (row, _) = picked.unwrap().ok().unwrap();
        // the adapter sends the provider model, so it must carry this row's own expansion too
        let costs = &server.executor.model_cost;
        let (adapter, expansion) = Adapter::select(&row, costs).unwrap();
        let label = match adapter {
            Adapter::Foundry => "foundry",
            Adapter::Bedrock => "bedrock",
            Adapter::Sagemaker => "sagemaker",
            Adapter::HuggingFace => "huggingface",
        };
        let sent = expansion.to_owned();
        (row.model_id, row.litellm_model, label, sent)
    };
    [pick(0_usize).await, pick(1_usize).await]
}

fn picked(named: &str, label: &'static str, sent: &str) -> Picked {
    (
        "shared".to_owned(),
        named.to_owned(),
        label,
        sent.to_owned(),
    )
}

#[tokio::test]
async fn shared_id_expands_each_row() {
    let expected = [
        picked("huggingface/org-a/query", "huggingface", "org-a/query"),
        picked("huggingface/org-b/query", "huggingface", "org-b/query"),
    ];
    assert_eq!(picks(SHARED, "emb-query").await, expected);
}

#[tokio::test]
async fn shared_id_qualifies_each_row() {
    let expected = [
        picked("azure_ai/embed", "foundry", "embed"),
        picked("azure_ai/azure_ai/embed", "foundry", "azure_ai/embed"),
    ];
    assert_eq!(picks(DECLARED, "emb-azure_ai/embed").await, expected);
}
