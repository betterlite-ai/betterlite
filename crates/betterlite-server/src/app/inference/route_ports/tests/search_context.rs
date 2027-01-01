use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router_ports::call_ports::call_types::vector::VectorContext;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use opentelemetry::Context;

// Observe the context the SDK would use for a router-managed embedding model.
pub(super) struct SearchContext;

#[async_trait]
impl GenericCallExecutor for SearchContext {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert_eq!(request.call_type, "avector_store_search");
        assert!(!request.args.contains_key("router"));
        assert!(
            !request
                .args
                .contains_key("_direct_vector_store_embedding_executor")
        );
        let scope = Context::current();
        let vector = scope.get::<VectorContext>().unwrap();
        Ok(GenericOutcome::Json(Json::Bool(vector.router.is_some())))
    }
}
