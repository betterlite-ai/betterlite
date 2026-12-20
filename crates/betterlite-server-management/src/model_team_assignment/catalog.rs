use async_trait::async_trait;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;

use crate::model_ptu_pricing::catalog::cost_map_entry;

// router.get_model_info for a deployment, object-safe so PatchSources can hold the live cost map.
#[async_trait]
pub trait LiveCostMap: Send + Sync {
    async fn cost_entry(
        &self,
        cipher: &DbCipher,
        stored_params: &JsonObject,
        incoming_model_info: &JsonObject,
    ) -> JsonObject;
}

// ModelMetadataSource returns an opaque future, so the adapter is what costs a lookup its entry.
#[async_trait]
impl<Source> LiveCostMap for Source
where
    Source: ModelMetadataSource + Send + Sync,
{
    async fn cost_entry(
        &self,
        cipher: &DbCipher,
        stored_params: &JsonObject,
        incoming_model_info: &JsonObject,
    ) -> JsonObject {
        let mut keys = ModelCostKeys::default();
        cost_map_entry(self, &mut keys, cipher, stored_params, incoming_model_info).await
    }
}
