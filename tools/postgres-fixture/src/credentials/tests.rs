#![cfg(test)]

use betterlite_secrets::secret_codec::decrypt_if_encrypted_with;
use secrecy::SecretString;

use crate::connection::{PostgresFixture, RandomDatabaseName};
use crate::finops::model::secret_eq;
use crate::seed::FixtureSeed;
use crate::tests::{fixture_scalar, postgres_url};

const SEED: &str = r#"{"credentials":{
    "signing_key":"test-signing-key",
    "rows":[
        {"credential_name":"cold","credential_values":{"api_key":"test-key","api_base":"test-base"},
         "credential_info":{"owner":"demo"}},
        {"credential_name":"other","credential_values":{"token":"test-token"}}
    ]
}}"#;

#[tokio::test]
async fn seeds_sealed_fields() {
    let seed: FixtureSeed = serde_json::from_str(SEED).unwrap();
    let fixture = PostgresFixture::provision_with_name_generator(
        Some(&postgres_url()),
        &seed,
        &mut RandomDatabaseName,
    )
    .resolve()
    .await
    .unwrap();
    let query = r#"SELECT credential_values->>'api_key' FROM "LiteLLM_CredentialsTable"
        WHERE credential_name='cold' AND credential_info->>'owner'='demo'
        AND credential_values->>'api_base' <> 'test-base'"#;
    let encrypted: String = fixture_scalar(&fixture, query).await;
    let second: String = fixture_scalar(&fixture, r#"SELECT credential_values->>'token'
        FROM "LiteLLM_CredentialsTable" WHERE credential_name='other' AND credential_info='{}'::jsonb"#).await;
    fixture.close_async().await.unwrap();
    let signing = SecretString::from("test-signing-key");
    let opened = decrypt_if_encrypted_with(&encrypted, &signing).unwrap();
    assert!(secret_eq(&opened, &SecretString::from("test-key")));
    let token = decrypt_if_encrypted_with(&second, &signing).unwrap();
    assert!(secret_eq(&token, &SecretString::from("test-token")));
}

#[test]
fn compares_redacted_secrets() {
    let seed: FixtureSeed = serde_json::from_str(SEED).unwrap();
    assert_eq!(seed, seed.clone());
    let changed: FixtureSeed = serde_json::from_str(&SEED.replace("test-key", "changed")).unwrap();
    assert_ne!(seed, changed);
    let debug = format!("{seed:?}");
    assert!(!debug.contains("test-key"));
    assert!(!debug.contains("test-signing-key"));
}
