use betterlite_server_management::model_ptu_pricing as shared;

// LiteLLM's _PTU_PRICED_PAIR: the two fields that make a deployment bill reserved capacity
pub const PTU_PRICED_PAIR: [&str; 2] = shared::PTU_PRICED_PAIR;

// both blobs of a deployment as LiteLLM dumps them with exclude_none, so a null reads as absent
pub type DeploymentBlobs<'blob> = shared::DeploymentBlobs<'blob>;

pub mod catalog {
    use betterlite_db::stored_cipher::DbCipher;
    use betterlite_models::model_catalog_keys::ModelCostKeys;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;
    use betterlite_server_management::model_ptu_pricing::catalog as shared;

    // a text base_model wins over the stored model, and a lookup that fails or finds nothing is an empty entry
    #[must_use]
    pub async fn cost_map_entry<Source>(
        source: &Source,
        keys: &mut ModelCostKeys,
        cipher: &DbCipher,
        stored_params: &JsonObject,
        incoming_model_info: &JsonObject,
    ) -> JsonObject
    where
        Source: ModelMetadataSource,
    {
        shared::cost_map_entry(source, keys, cipher, stored_params, incoming_model_info).await
    }

    #[must_use]
    pub fn loaded_catalog_entry(
        incoming_model_info: &JsonObject,
        catalog: &dyn shared::LoadedCatalog,
    ) -> JsonObject {
        shared::loaded_catalog_entry(incoming_model_info, catalog)
    }
}

pub mod delta {
    use betterlite_models::model_registration::JsonObject;
    use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
    use betterlite_server_management::model_ptu_pricing::delta as shared;

    use super::DeploymentBlobs;
    use super::error::PtuPricingError;

    pub type PtuPatch<'patch> = shared::PtuPatch<'patch>;
    pub type PtuPricingDelta = shared::PtuPricingDelta;

    // a patch that takes a deployment off PTU drops the zeros PTU wrote, or the deployment would serve for free
    pub async fn ptu_pricing_delta(
        stored_model_info: &JsonObject,
        blobs: DeploymentBlobs<'_>,
        patch: PtuPatch<'_>,
        attribution: &dyn PtuAttribution,
    ) -> Result<PtuPricingDelta, PtuPricingError> {
        shared::ptu_pricing_delta(stored_model_info, blobs, patch, attribution).await
    }
}

pub mod error {
    use betterlite_server_management::model_ptu_pricing::error as shared;

    pub type PtuPricingError = shared::PtuPricingError;
}

pub mod prices {
    use betterlite_models::decisions::Json;
    use betterlite_server_management::model_ptu_pricing::prices as shared;

    #[must_use]
    pub fn is_nonzero_rate(value: &Json) -> bool {
        shared::is_nonzero_rate(value)
    }

    // an all-zero table is how a rate is expressed as free
    #[must_use]
    pub fn is_nonzero_price(value: &Json) -> bool {
        shared::is_nonzero_price(value)
    }

    #[must_use]
    pub fn is_zero_price(value: &Json) -> bool {
        shared::is_zero_price(value)
    }
}

pub mod zeroed {
    use betterlite_models::model_registration::JsonObject;
    use betterlite_models::ptu_pricing::zeroed::PtuZeroedPricing;
    use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
    use betterlite_server_management::model_ptu_pricing::zeroed as shared;

    use super::DeploymentBlobs;
    use super::error::PtuPricingError;

    // only a price the caller supplies is refused; one already stored is zeroed on the next save instead
    pub async fn check_ptu_unpriced(
        model_info: &JsonObject,
        supplied: &JsonObject,
        attribution: &dyn PtuAttribution,
    ) -> Result<(), PtuPricingError> {
        shared::check_ptu_unpriced(model_info, supplied, attribution).await
    }

    // empty unless the deployment bills reserved capacity, since per-token rates would charge the same traffic twice
    pub async fn ptu_zeroed_pricing(
        blobs: DeploymentBlobs<'_>,
        supplied: &JsonObject,
        attribution: &dyn PtuAttribution,
    ) -> Result<PtuZeroedPricing, PtuPricingError> {
        shared::ptu_zeroed_pricing(blobs, supplied, attribution).await
    }

    pub fn write_ptu_pricing(
        pricing: &PtuZeroedPricing,
        blob: &mut JsonObject,
    ) -> Result<(), PtuPricingError> {
        shared::write_ptu_pricing(pricing, blob)
    }

    // the deployment add_new_model stores: its own litellm_params are both the supplied and the stored prices
    pub async fn ptu_priced_deployment(
        litellm_params: &mut JsonObject,
        model_info: &mut JsonObject,
        attribution: &dyn PtuAttribution,
    ) -> Result<(), PtuPricingError> {
        shared::ptu_priced_deployment(litellm_params, model_info, attribution).await
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use betterlite_server_management::model_ptu_pricing::testing as shared;

    pub type CostMap = shared::CostMap;
    pub type Unreachable = shared::Unreachable;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use async_trait::async_trait;
    use betterlite_db::stored_cipher::DbCipher;
    use betterlite_models::decisions::Json;
    use betterlite_models::model_catalog_keys::ModelCostKeys;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
    use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
    use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
    use secrecy::SecretString;

    use super::DeploymentBlobs;
    use super::catalog::{cost_map_entry, loaded_catalog_entry};
    use super::delta::{PtuPatch, ptu_pricing_delta};
    use super::error::PtuPricingError;
    use super::prices::{is_nonzero_price, is_nonzero_rate, is_zero_price};
    use super::testing::CostMap;
    use super::zeroed::{
        check_ptu_unpriced, ptu_priced_deployment, ptu_zeroed_pricing, write_ptu_pricing,
    };

    const PTU: &str =
        r#"{"id": "m1", "team_id": "t1", "ptu_count": 2, "cost_per_ptu_per_hour": 1.5}"#;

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
        let entry =
            cost_map_entry(&catalog, &mut keys, &cipher(), &params, &JsonObject::new()).await;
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
}
