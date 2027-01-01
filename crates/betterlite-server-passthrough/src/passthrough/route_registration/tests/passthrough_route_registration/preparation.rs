use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::ports::{
    OidcHttp, OidcHttpError, OidcRequest, OidcResponse,
};
use tokio::task::yield_now;

use super::{
    SharedPassThroughRoutes, initialize_pass_through_endpoints, parse_endpoint, registry_keys,
    secrets, shared,
};

struct HeaderSource(SharedPassThroughRoutes);

impl OidcHttp for HeaderSource {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            yield_now().await;
            let state = self.0.try_lock().unwrap();
            assert!(state.registry.registrations.is_empty());
            drop(state);
            Ok(OidcResponse {
                status: 200,
                body: b"token".to_vec(),
            })
        })
    }
}

#[tokio::test]
async fn endpoint_headers_resolve_before_locking_and_publishing_the_batch() {
    let routes = shared();
    let mut lookup = secrets();
    lookup.oidc_http = Arc::new(HeaderSource(Arc::clone(&routes)));
    let batch = [
        parse_endpoint(
            r#"{"id":"a","path":"/first","target":"https://upstream","methods":["GET"]}"#,
        ),
        parse_endpoint(
            r#"{"id":"b","path":"/next","target":"https://upstream","methods":["GET"],"headers":{"token":"os.environ/oidc/google/app"}}"#,
        ),
    ];
    let environment = BTreeMap::new();
    let installation =
        initialize_pass_through_endpoints(&routes, &batch, None, &lookup, &environment);
    installation.await.unwrap();
    assert_eq!(
        registry_keys(&routes),
        ["a:exact:/first:GET", "b:exact:/next:GET"]
    );
}
