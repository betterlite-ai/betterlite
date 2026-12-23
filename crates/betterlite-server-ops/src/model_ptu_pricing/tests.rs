#![cfg(test)]

use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::model_ptu_pricing::DeploymentBlobs;
use betterlite_server_management::model_ptu_pricing::catalog::{
    cost_map_entry, loaded_catalog_entry,
};
use betterlite_server_management::model_ptu_pricing::delta::{PtuPatch, ptu_pricing_delta};
use betterlite_server_management::model_ptu_pricing::error::PtuPricingError;
use betterlite_server_management::model_ptu_pricing::prices::{
    is_nonzero_price, is_nonzero_rate, is_zero_price,
};
use betterlite_server_management::model_ptu_pricing::testing::CostMap;
use betterlite_server_management::model_ptu_pricing::zeroed::{
    check_ptu_unpriced, ptu_priced_deployment, ptu_zeroed_pricing, write_ptu_pricing,
};
use secrecy::SecretString;

const PTU: &str = r#"{"id": "m1", "team_id": "t1", "ptu_count": 2, "cost_per_ptu_per_hour": 1.5}"#;

struct Attribution(bool);

#[async_trait]
impl PtuAttribution for Attribution {
    async fn enabled(&self) -> bool {
        self.0
    }
}

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("b836-salt".to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

#[test]
fn price_scalars_tell_zero_from_a_rate() {
    let zero: Json = serde_json::from_str("0.0").unwrap();
    let rate: Json = serde_json::from_str("0.000002").unwrap();
    let free: Json = serde_json::from_str(r#"{"search_context_size_low": 0}"#).unwrap();
    assert!(!is_nonzero_rate(&zero));
    assert!(is_nonzero_rate(&rate));
    assert!(is_nonzero_price(&rate));
    assert!(!is_nonzero_price(&free));
    assert!(is_zero_price(&zero));
    assert!(!is_zero_price(&rate));
}

#[tokio::test]
async fn catalog_entries_come_from_the_stored_model_and_the_loaded_catalog() {
    let catalog = CostMap::new(
        BTreeMap::from([(
            "azure/gpt-4o".to_owned(),
            object(r#"{"input_cost_per_token": 0.0000025}"#),
        )]),
        false,
    );
    let mut keys = ModelCostKeys::default();
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text("azure/gpt-4o".to_owned()));
    let entry = cost_map_entry(&catalog, &mut keys, &cipher(), &params, &JsonObject::new()).await;
    assert_eq!(entry, object(r#"{"input_cost_per_token": 0.0000025}"#));
    let loaded = loaded_catalog_entry(&object(r#"{"key": "azure/gpt-4o"}"#), &catalog);
    assert_eq!(loaded, object(r#"{"input_cost_per_token": 0.0000025}"#));
}

#[tokio::test]
async fn a_priced_ptu_deployment_is_refused_through_the_facade() {
    let priced = check_ptu_unpriced(
        &object(PTU),
        &object(r#"{"input_cost_per_token": 0.000002}"#),
        &Attribution(true),
    )
    .await;
    assert!(matches!(priced, Err(PtuPricingError::Priced { .. })));
    check_ptu_unpriced(&object(PTU), &object(r#"{"rpm": 5}"#), &Attribution(true))
        .await
        .unwrap();
}

#[tokio::test]
async fn zeroed_pricing_and_the_delta_reach_the_shared_rules() {
    let info = object(PTU);
    let params = object(r#"{"model": "azure/gpt-4o", "input_cost_per_token": 0}"#);
    let blobs = DeploymentBlobs {
        model_info: &info,
        litellm_params: &params,
    };
    let supplied = object(r#"{"input_cost_per_token": 0}"#);
    let pricing = ptu_zeroed_pricing(blobs, &supplied, &Attribution(true))
        .await
        .unwrap();
    assert!(!pricing.entries.is_empty());
    let mut written = JsonObject::new();
    write_ptu_pricing(&pricing, &mut written).unwrap();
    assert!(written.contains_key("tiered_pricing"));
    let patch = PtuPatch {
        litellm_params: Some(&supplied),
        model_info: None,
    };
    let delta = ptu_pricing_delta(&info, blobs, patch, &Attribution(true))
        .await
        .unwrap();
    assert!(!delta.written.entries.is_empty());
}

#[tokio::test]
async fn priced_deployment_zeroes_both_blobs_through_the_facade() {
    let mut params = object(r#"{"model": "azure/gpt-4o", "input_cost_per_token": 0}"#);
    let mut info = object(PTU);
    ptu_priced_deployment(&mut params, &mut info, &Attribution(true))
        .await
        .unwrap();
    assert!(params.contains_key("tiered_pricing"));
    assert!(info.contains_key("tiered_pricing"));
}
