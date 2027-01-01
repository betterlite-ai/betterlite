use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_core::api::request_setup_options::CallbackVarsDecryption;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use std::sync::Arc;

pub(super) struct Decrypt(pub(super) Arc<DbCipher>);

impl CallbackVarsDecryption for Decrypt {
    fn decrypt(&self, metadata: &Metadata) -> Metadata {
        let Ok(Json::Object(decrypted)) = self.0.decrypt(&Json::Object(metadata.clone())) else {
            return metadata.clone();
        };
        decrypted
    }
}
