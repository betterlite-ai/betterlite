use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use tower::ServiceExt as _;

use crate::api::vector_file_mutation_routes::routes;
use crate::api::vector_file_mutation_routes::state::VectorFileMutationRoutesState;
use crate::api::vector_file_routes::tests::support::{
    Catalog, Grants, Processor, Reply, Setup, build as build_files,
};
use crate::auth::auth_identity::AuthContext;

// The mutation state over the read state, with the default body settings every route would get
pub(crate) fn build(setup: Setup) -> Arc<VectorFileMutationRoutesState<Catalog, Grants>> {
    Arc::new(VectorFileMutationRoutesState {
        files: build_files(setup),
        request_body: Settings::default(),
        limits: ApiLimits::default(),
    })
}

// A state over the pieces a scenario sets; the grant lookup always allows, as an unconfigured proxy's does
pub(crate) fn state_with(
    processor: Arc<Processor>,
    catalog: Option<Catalog>,
    checker: Option<Arc<dyn ManagedResourceAccessChecker>>,
    require_managed_files: bool,
    registry: Option<Vec<LiteLlmManagedVectorStore>>,
) -> Arc<VectorFileMutationRoutesState<Catalog, Grants>> {
    build(Setup {
        catalog,
        grants: Grants::default(),
        checker,
        require_managed_files,
        registry,
        processor,
    })
}

// One request through the mutation router with a JSON content type, as a proxy client sends it
pub(crate) async fn call(
    state: &Arc<VectorFileMutationRoutesState<Catalog, Grants>>,
    caller: Option<&AuthContext>,
    (method, uri): (&str, &str),
    payload: &str,
    headers: &[(&str, &str)],
) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    if !headers
        .iter()
        .any(|(name, _value)| name.eq_ignore_ascii_case("content-type"))
    {
        builder = builder.header("content-type", "application/json");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    if let Some(context) = caller {
        builder = builder.extension(context.clone());
    }
    let request = builder.body(Body::from(payload.to_owned())).unwrap();
    let response = routes(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap();
    Reply {
        status,
        headers: response_headers,
        body,
    }
}
