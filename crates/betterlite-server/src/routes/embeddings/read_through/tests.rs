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

#[tokio::test]
async fn shared_id_expands_each_row() {
    let state = fixtures::installed(SHARED, SHARED);
    let router = state.shared.router.get().unwrap();
    let (view, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    let catalog: CatalogView<'_> = (&router, &view, &indexes);
    let lookup = LookupRequest {
        model: "emb-query",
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
        let (adapter, name) = Adapter::select(&row, costs).unwrap();
        assert!(matches!(adapter, Adapter::HuggingFace));
        (
            row.model_id.clone(),
            row.litellm_model.clone(),
            name.to_owned(),
        )
    };
    let first = pick(0_usize).await;
    assert_eq!(
        first,
        (
            "shared".to_owned(),
            "huggingface/org-a/query".to_owned(),
            "org-a/query".to_owned()
        )
    );
    let second = pick(1_usize).await;
    assert_eq!(
        second,
        (
            "shared".to_owned(),
            "huggingface/org-b/query".to_owned(),
            "org-b/query".to_owned()
        )
    );
}
