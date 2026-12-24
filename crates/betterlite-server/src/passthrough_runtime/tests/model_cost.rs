#![cfg(test)]

use std::sync::Arc;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use rust_decimal::Decimal;

use super::super::{PassThroughRuntime, RuntimeInputs};
use super::{base, dispatch};

const TYPESAFE_CALL: &str =
    r#"{"model": "swapped-typesafe-model", "usage": {"input_tokens": 10, "output_tokens": 5}}"#;
const SWAPPED_RATES: &str = r#"{"typesafe/swapped-typesafe-model": {"litellm_provider": "typesafe", "input_cost_per_token": 0.5, "output_cost_per_token": 1}}"#;

async fn typesafe_cost(runtime: &PassThroughRuntime) -> Decimal {
    let route = ("https://example.invalid/request", Some("typesafe"));
    let payload = dispatch(runtime, route, TYPESAFE_CALL)
        .await
        .expect("the typesafe call is logged");
    let Some(Json::Number(cost)) = payload.kwargs.entries.get("response_cost") else {
        panic!("the typesafe kwargs carry a numeric response_cost");
    };
    cost.to_string().parse().expect("the cost is a decimal")
}

// the typesafe leaf the runtime builds prices each call from the map RuntimeInputs' store holds at that call
#[tokio::test]
async fn passthrough_runtime_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::bundled());
    let runtime = PassThroughRuntime::new(RuntimeInputs {
        model_cost: Arc::clone(&store),
        ..base()
    });
    assert_eq!(typesafe_cost(&runtime).await, Decimal::ZERO);
    let catalog = ModelCatalog::parse(SWAPPED_RATES.as_bytes(), UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    assert_eq!(typesafe_cost(&runtime).await, Decimal::TEN);
}
