#![cfg(test)]

use betterlite_core::api::model_credentials::{CredentialSource as _, trusted_snapshot};
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::support::{NAMED_ACCOUNT_CONFIG, Scenario, boot};
use crate::api::batch_create_route::access::{CredentialUse, ModelAccess};
use crate::api::batch_list_route::credentials::RouteCatalog;
use crate::api::container_file_requests::tests::support::caller;
use crate::api::file_content_route::catalog::{ConfigCatalog, file_pins, vertex_fields};
use crate::state::ServerState;

const DEPLOYMENTS: &str = r#"
general_settings: {master_key: sk-test}
model_list:
  - model_name: north
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://same.example", vertex_credentials: n.json, gcs_bucket_name: alpha}
    model_info: {id: first, supported_environments: [development]}
  - model_name: south
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://same.example", vertex_credentials: s.json, gcs_bucket_name: beta}
    model_info: {id: second}
"#;

fn filtered_deployments() -> Arc<ServerState> {
    let case = Scenario {
        config: DEPLOYMENTS.to_owned(),
        env: BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]),
    };
    boot(&case)
}

#[tokio::test]
async fn diagnostic_text_does_not_select_vertex_credentials() {
    let server = filtered_deployments();
    let access = ModelAccess::new(&server);
    let principal = caller("reader").principal;
    let context = "model lookup";
    let upload = access
        .credentials_for(&principal, "second", context, CredentialUse::Upload)
        .await;
    assert!(upload.is_ok_and(|fields| {
        fields.contains_key(SLOT) && !fields.contains_key("vertex_credentials")
    }));
    let batch = access.credentials(&principal, "second", context).await;
    assert!(batch.is_ok_and(|fields| {
        !fields.contains_key(SLOT) && fields.contains_key("vertex_credentials")
    }));
}

#[tokio::test]
async fn batch_catalog_resolves_the_selected_account_and_bucket() {
    let server = filtered_deployments();
    let list = RouteCatalog { server: &server };
    let fields = list
        .credentials_with_provider("south", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        fields["vertex_credentials"],
        Json::Text("s.json".to_owned())
    );
    assert_eq!(fields["gcs_bucket_name"], Json::Text("beta".to_owned()));
}

#[tokio::test]
async fn file_catalog_pins_the_active_deployment_privately() {
    let server = filtered_deployments();
    let files = ConfigCatalog {
        router: server.shared.router.get().unwrap(),
    };
    let selected = files
        .credentials_with_provider("second", None)
        .unwrap()
        .unwrap();
    assert_eq!(files.router.catalog_snapshot().models.len(), 1);
    assert_eq!(selected[SLOT], Json::Text("second".to_owned()));
    let private = vertex_fields(&server.shared, "second").unwrap();
    assert_eq!(
        private["vertex_credentials"],
        Json::Text("s.json".to_owned())
    );
    assert_eq!(private["gcs_bucket_name"], Json::Text("beta".to_owned()));
    assert!(vertex_fields(&server.shared, "first").is_err());
    assert!(vertex_fields(&server.shared, "south").is_err());
    assert!(!selected.contains_key("vertex_credentials"));
    assert!(
        files
            .credentials_with_provider("missing", None)
            .unwrap()
            .is_none()
    );
}

#[rstest]
#[case::wildcard(Some("gemini-2.5-flash-lite"), true)]
#[case::provider(None, false)]
#[tokio::test]
async fn named_account_overrides_inline(#[case] model: Option<&str>, #[case] legacy: bool) {
    let flag = if legacy { "true" } else { "false" };
    let server = boot(&Scenario {
        config: NAMED_ACCOUNT_CONFIG.replace("LEGACY_FLAG", flag),
        env: BTreeMap::new(),
    });
    let mut fields = JsonObject::new();
    fields.insert(SLOT.to_owned(), Json::Text("south-id".to_owned()));
    if let Some(name) = model {
        fields.insert("model".to_owned(), Json::Text(name.to_owned()));
    }
    let mut pins = trusted_snapshot(&fields);
    file_pins(&server.shared, &mut pins).unwrap();
    let values = &pins.values;
    assert_eq!(
        values["vertex_credentials"].expose_secret(),
        r#"{"project_id": "team"}"#
    );
    assert_eq!(
        values["vertex_ai_credentials"].expose_secret(),
        r#"{"project_id": "alias"}"#
    );
    assert_eq!(values["gcs_bucket_name"].expose_secret(), "shared");
    assert_eq!(values["allow_legacy_cloud_file_ids"].expose_secret(), flag);
    assert_eq!(values["custom_endpoint"].expose_secret(), flag);
    assert_eq!(values["extra_headers"].expose_secret(), "{}");
    assert_eq!(
        pins.values.get("model").map(|name| name.expose_secret()),
        model
    );
}
