use std::sync::Arc;

use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_core::api::request_setup_options::CallbackVarsDecryption;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;

// key generation stores callback_vars encrypted, so the tenant resolver reads them through decrypt_callback_vars
pub struct StoredDecryption {
    pub cipher: Arc<DbCipher>,
}

impl CallbackVarsDecryption for StoredDecryption {
    fn decrypt(&self, metadata: &Metadata) -> Metadata {
        // LiteLLM passes a metadata that does not convert through unchanged
        match self.cipher.decrypt(&Json::Object(metadata.clone())) {
            Ok(Json::Object(plain)) => plain,
            Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | Err(_) => metadata.clone(),
        }
    }
}
