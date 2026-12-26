use std::sync::Arc;

use axum::http::StatusCode;
use rstest::rstest;

use super::support::{AZURE_BASE, AZURE_KEY, Fakes, authenticated, error_message, send};
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_openai_routes::tests::testing::credentials;

const BASE_REQUIRED: &str =
    "Required 'AZURE_API_BASE' in environment to make pass-through calls to Azure.";
const KEY_REQUIRED: &str =
    "Required 'AZURE_API_KEY' in environment to make pass-through calls to Azure.";

#[rstest]
#[case::azure("/azure/v1/models")]
#[case::azure_ai("/azure_ai/v1/models")]
#[tokio::test]
async fn falls_back_to_the_azure_base_and_key(#[case] uri: &str) {
    let fakes = Fakes::new();
    let query = "?api-version=2024-02-01";
    let response = send(&fakes, authenticated("GET", &format!("{uri}{query}"))).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let routes = fakes.handler.routes();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].target, "https://azure.test/v1/models");
    assert_eq!(routes[0].provider.as_deref(), Some("azure"));
    assert_eq!(routes[0].request_uri, format!("{uri}{query}"));
    assert_eq!(
        routes[0].headers,
        vec![
            ("api-key".to_owned(), AZURE_KEY.to_owned()),
            ("authorization".to_owned(), format!("Bearer {AZURE_KEY}")),
        ]
    );
}

#[rstest]
#[case::missing_base(&[("AZURE_API_KEY", AZURE_KEY)], BASE_REQUIRED)]
#[case::empty_base(&[("AZURE_API_BASE", ""), ("AZURE_API_KEY", AZURE_KEY)], BASE_REQUIRED)]
#[case::missing_key(&[("AZURE_API_BASE", AZURE_BASE)], KEY_REQUIRED)]
#[case::empty_key(&[("AZURE_API_BASE", AZURE_BASE), ("AZURE_API_KEY", "")], KEY_REQUIRED)]
#[case::both_missing(&[], BASE_REQUIRED)]
#[tokio::test]
async fn reports_the_missing_azure_environment(
    #[case] entries: &[(&str, &str)],
    #[case] expected: &str,
) {
    let mut fakes = Fakes::new();
    fakes.credentials = Arc::new(SharedEndpointRouter::from(credentials(entries)));
    let response = send(&fakes, authenticated("GET", "/azure/v1/models")).await;
    assert_eq!(
        error_message(response).await,
        (StatusCode::INTERNAL_SERVER_ERROR, expected.to_owned())
    );
    assert!(fakes.handler.routes().is_empty());
}
