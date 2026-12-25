use std::collections::BTreeMap;
use std::convert::Infallible;

use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, StoredCipher, StoredValue,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use thiserror::Error;
use tokio_postgres::Client;

use crate::dashboard::payload::JsonPayload;
use crate::finops::model::secret_eq;

mod tests;

#[derive(Debug, Clone, Deserialize)]
#[serde(transparent)]
struct Secret(SecretString);

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        secret_eq(&self.0, &other.0)
    }
}

impl Eq for Secret {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialSeed {
    signing_key: Secret,
    rows: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    #[serde(rename = "credential_name")]
    name: String,
    #[serde(rename = "credential_values")]
    values: BTreeMap<String, Secret>,
    #[serde(default, rename = "credential_info")]
    info: BTreeMap<String, JsonPayload>,
}

#[derive(Debug, Error)]
pub enum SeedError {
    #[error("could not encrypt a credential field")]
    Encryption(#[from] SecretError),
    #[error("could not serialize a credential column")]
    Json(#[from] serde_json::Error),
    #[error("could not insert a credential")]
    Insert(#[from] tokio_postgres::Error),
}

const INSERT: &str = r#"INSERT INTO "LiteLLM_CredentialsTable"
    (credential_id, credential_name, credential_values, credential_info, created_by, updated_by)
    VALUES ($1, $2, $3::text::jsonb, $4::text::jsonb, 'fixture', 'fixture')"#;

pub(crate) async fn seed(client: &Client, credentials: &CredentialSeed) -> Result<(), SeedError> {
    let cipher = StoredCipher {
        settings: CipherSettings {
            signing_key: Some(credentials.signing_key.0.clone()),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    for (index, row) in credentials.rows.iter().enumerate() {
        let id = format!("credential-{index}");
        let mut values = BTreeMap::new();
        for (field, secret) in &row.values {
            let plain = StoredValue::<Infallible>::Text(secret.0.clone());
            let sealed = match cipher.encrypt_value(plain, None)? {
                StoredValue::Text(text) => text,
                StoredValue::Other(never) => match never {},
            };
            values.insert(field, sealed.expose_secret().to_owned());
        }
        let encrypted = serde_json::to_string(&values)?;
        let info = serde_json::to_string(&row.info)?;
        client
            .execute(INSERT, &[&id, &row.name, &encrypted, &info])
            .await?;
    }
    Ok(())
}
