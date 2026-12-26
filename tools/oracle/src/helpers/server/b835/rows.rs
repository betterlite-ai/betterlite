use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server_management::model_patch::store::StoredRow;
use betterlite_server_management::model_team_assignment::types::StoredDeployment;
use secrecy::SecretString;

use super::StoredInput;

pub(super) const MODEL_ID: &str = "m-1";
const SEED: &str = "seed";

pub(super) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(String::from("model-patch-oracle-key"))),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(super) fn stored_row(input: &StoredInput) -> StoredRow {
    row_of(
        &input.model_name,
        input.litellm_params.clone(),
        input.model_info.clone(),
        input.blocked,
        SEED,
    )
}

pub(super) fn row_of(
    model_name: &str,
    params: JsonObject,
    info: JsonObject,
    blocked: bool,
    updated_by: &str,
) -> StoredRow {
    let mut dump = JsonObject::new();
    dump.insert("model_id".to_owned(), Json::Text(MODEL_ID.to_owned()));
    dump.insert("model_name".to_owned(), Json::Text(model_name.to_owned()));
    dump.insert("litellm_params".to_owned(), Json::Object(params.clone()));
    dump.insert("model_info".to_owned(), Json::Object(info.clone()));
    dump.insert("blocked".to_owned(), Json::Bool(blocked));
    dump.insert("created_by".to_owned(), Json::Text(SEED.to_owned()));
    dump.insert("updated_by".to_owned(), Json::Text(updated_by.to_owned()));
    StoredRow {
        deployment: StoredDeployment {
            model_id: MODEL_ID.to_owned(),
            model_name: model_name.to_owned(),
            litellm_params: params,
            model_info: info,
            blocked,
        },
        dump,
    }
}
