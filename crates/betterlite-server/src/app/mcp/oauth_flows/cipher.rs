pub(crate) mod tests;

use std::sync::Arc;

use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_secrets::secret_codec::{DecryptPolicy, FailureLog, FailureValue, StoredValue};
use secrecy::{ExposeSecret as _, SecretString};

// decrypt_value_helper's defaults: an error log and None, so a tampered or foreign value never comes back as text
const SEALED_FAILURE: DecryptPolicy = DecryptPolicy {
    log: FailureLog::Error,
    value: FailureValue::Nothing,
};

// B7530's cipher for the OAuth state, the sealed codes and the bridge payloads, over the salt-key codec every table uses
pub struct StoredSealCipher {
    pub cipher: Arc<DbCipher>,
}

impl StoredSealCipher {
    // decrypt_value_helper on one field, whose policy picks the failure's log level and value
    #[must_use]
    pub fn open(&self, value: &str, field: &str, policy: DecryptPolicy) -> Option<String> {
        let stored = StoredValue::<()>::Text(SecretString::from(value));
        match self.cipher.decrypt_value(stored, field, policy)? {
            StoredValue::Text(text) => Some(text.expose_secret().to_owned()),
            StoredValue::Other(()) => None,
        }
    }
}

impl SealCipher for StoredSealCipher {
    fn encrypt(&self, plain: &str) -> String {
        let sealed = self
            .cipher
            .encrypt_value(StoredValue::<()>::Text(SecretString::from(plain)), None);
        match sealed {
            Ok(StoredValue::Text(text)) => text.expose_secret().to_owned(),
            Ok(StoredValue::Other(())) => String::new(),
            // LiteLLM raises here; the port cannot fail, so the empty value is one no decrypt opens
            Err(error) => {
                tracing::error!(error = %error, "Error encrypting value");
                String::new()
            }
        }
    }

    fn decrypt(&self, value: &str, field: &str) -> Option<String> {
        self.open(value, field, SEALED_FAILURE)
    }
}
