#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router_ports::router_caches::reads::CatalogView;

use crate::routes::embeddings::provider::registration::registered;
use crate::routes::embeddings::stepped::expanded;
use crate::routes::embeddings::tests as fixtures;
use crate::routes::embeddings::wildcard::{Source, candidates};

// Weights, mocks or any other setting would tell the rows apart, so only the model template differs.
const SHARED: &str = "- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: huggingface/org-a/*, api_key: own}}
- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: huggingface/org-b/*, api_key: own}}";

// Unqualifying both templates would leave the same row twice, so each must keep its own registration.
const DECLARED: &str = "- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: '*', custom_llm_provider: azure_ai, api_key: own, api_base: 'http://127.0.0.1:1'}}
- {model_name: emb-*, model_info: {id: shared}, litellm_params: {model: 'azure_ai/*', custom_llm_provider: azure_ai, api_key: own, api_base: 'http://127.0.0.1:1'}}";

// The deployment id, the model name the response reports, the adapter and the model it sends.
type Picked = [String; 4];

fn picks(rows: &str, model: &str) -> [Picked; 2] {
    let state = fixtures::installed(rows, rows);
    let router = state.shared.router.get().unwrap();
    let (view, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    let catalog: CatalogView<'_> = (&router, &view, &indexes);
    let lookup = LookupRequest {
        model,
        specific_deployment: false,
        authority: Authority::default(),
    };
    let (_, Source::Pattern(pairs)) = candidates(catalog, &lookup, &state).unwrap() else {
        panic!("expected both registrations to match the wildcard");
    };
    assert_eq!(pairs.len(), 2);
    let decoded = |index: usize| {
        let pair = &pairs[index];
        let mut args = pair.deployment.litellm_params.clone();
        args.insert("model".to_owned(), Json::Text(pair.model.clone()));
        let (selected, source) = registered(&state, catalog, &lookup, "shared", &args).unwrap();
        assert_eq!(selected, pair.deployment);
        let (row, _) = expanded(&state, &selected, &source).unwrap();
        let costs = &state.executor.model_cost;
        let (adapter, expansion) = Adapter::select(&row, costs).unwrap();
        let label = match adapter {
            Adapter::Foundry => "foundry",
            Adapter::Bedrock => "bedrock",
            Adapter::Sagemaker => "sagemaker",
            Adapter::HuggingFace => "huggingface",
        };
        let sent = expansion.to_owned();
        [row.model_id, row.litellm_model, label.to_owned(), sent]
    };
    [decoded(0), decoded(1)]
}

#[test]
fn shared_id_requires_the_selected_credentials() {
    let state = fixtures::installed(SHARED, SHARED);
    let router = state.shared.router.get().unwrap();
    let catalog: CatalogView<'_> = (
        &router,
        &router.catalog_snapshot(),
        &router.indexes_snapshot(),
    );
    let lookup = LookupRequest {
        model: "emb-query",
        specific_deployment: false,
        authority: Authority::default(),
    };
    let mut args = catalog.1.models[0].litellm_params.clone();
    args.insert(
        "model".to_owned(),
        Json::Text("huggingface/org-a/query".to_owned()),
    );
    args.insert("api_key".to_owned(), Json::Text("other".to_owned()));
    assert!(registered(&state, catalog, &lookup, "shared", &args).is_err());
}

#[test]
fn shared_id_expands_each_row() {
    let expected = [
        [
            "shared",
            "huggingface/org-a/query",
            "huggingface",
            "org-a/query",
        ],
        [
            "shared",
            "huggingface/org-b/query",
            "huggingface",
            "org-b/query",
        ],
    ];
    assert_eq!(picks(SHARED, "emb-query"), expected);
}

#[test]
fn shared_id_qualifies_each_row() {
    let expected = [
        ["shared", "azure_ai/embed", "foundry", "embed"],
        [
            "shared",
            "azure_ai/azure_ai/embed",
            "foundry",
            "azure_ai/embed",
        ],
    ];
    assert_eq!(picks(DECLARED, "emb-azure_ai/embed"), expected);
}
