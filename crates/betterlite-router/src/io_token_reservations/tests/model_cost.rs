use std::sync::Arc;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::CatalogSnapshot;

use super::support::{self, Behavior, RecordingCounter};

#[tokio::test]
async fn io_token_reservations_follows_a_swapped_cost_map() {
    let counter = Arc::new(RecordingCounter::new(Behavior::Record, Behavior::Record));
    let reservations = support::service(counter, Some(10));
    let deployment = support::deployment(None, Some(20_000));
    let first = reservations
        .pre_call_check(&deployment, &mut support::body())
        .await
        .unwrap()
        .unwrap();
    // gpt-4o's max_output_tokens in the pinned catalog
    assert_eq!(first.otpm_reserved, 0x4000);
    let swapped = ModelCatalog::parse(
        br#"{"gpt-4o": {"litellm_provider": "openai", "max_output_tokens": 512}}"#,
        UnknownFields::Reject,
    )
    .unwrap();
    reservations
        .model_cost
        .store(Arc::new(CatalogSnapshot::from(Arc::new(swapped))));
    let second = reservations
        .pre_call_check(&deployment, &mut support::body())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.otpm_reserved, 512);
}
