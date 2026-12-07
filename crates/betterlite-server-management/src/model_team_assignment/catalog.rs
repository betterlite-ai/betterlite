use async_trait::async_trait;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::request_pricing::fields::COST_MAP_LOOKUP_KEY;
use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;
use betterlite_secrets::secret_codec::{DecryptPolicy, FailureLog, FailureValue, StoredValue};
use secrecy::{ExposeSecret as _, SecretString};

// router.get_model_info for a deployment: the live cost map entry the echoed-price check compares against.
#[async_trait]
pub trait LiveCostMap: Send + Sync {
    async fn model_info(&self, model: &str) -> Option<JsonObject>;
}

#[async_trait]
impl<Source> LiveCostMap for Source
where
    Source: ModelMetadataSource + Send + Sync + ?Sized,
{
    async fn model_info(&self, model: &str) -> Option<JsonObject> {
        let mut keys = ModelCostKeys::default();
        self.get_model_info(model, &mut keys).await.ok().flatten()
    }
}

// GetModelCostMap.loaded_model_cost_map: the catalog as loaded, before the router rewrites an entry with a deployment's overrides.
pub trait LoadedCatalog: Send + Sync {
    fn entry(&self, key: &str) -> Option<JsonObject>;
}

// a text base_model wins over the stored model, and a lookup that fails or finds nothing is an empty entry
#[must_use]
pub async fn cost_map_entry(
    source: &dyn LiveCostMap,
    cipher: &DbCipher,
    stored_params: &JsonObject,
    incoming_model_info: &JsonObject,
) -> JsonObject {
    let lookup = match incoming_model_info.get("base_model") {
        Some(Json::Text(base_model)) => Some(base_model.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            decrypted_model(cipher, stored_params.get("model"))
        }
    };
    let Some(model) = lookup else {
        return JsonObject::new();
    };
    source.model_info(&model).await.unwrap_or_default()
}

#[must_use]
pub fn loaded_catalog_entry(
    incoming_model_info: &JsonObject,
    catalog: &dyn LoadedCatalog,
) -> JsonObject {
    match incoming_model_info.get(COST_MAP_LOOKUP_KEY) {
        Some(Json::Text(key)) => catalog.entry(key).unwrap_or_default(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            JsonObject::new()
        }
    }
}

// decrypt_value_helper with exception_type="debug" and return_original_value=True: a value that does not open stays as stored
fn decrypted_text(cipher: &DbCipher, stored: &str, field: &str) -> String {
    let policy = DecryptPolicy {
        log: FailureLog::Debug,
        value: FailureValue::Original,
    };
    let sealed = StoredValue::<()>::Text(SecretString::from(stored.to_owned()));
    match cipher.decrypt_value(sealed, field, policy) {
        Some(StoredValue::Text(opened)) => opened.expose_secret().to_owned(),
        Some(StoredValue::Other(())) | None => stored.to_owned(),
    }
}

// _decrypted_model: a stored model that is not text names no model
fn decrypted_model(cipher: &DbCipher, stored_model: Option<&Json>) -> Option<String> {
    match stored_model {
        Some(Json::Text(stored)) => Some(decrypted_text(cipher, stored, "model")),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
