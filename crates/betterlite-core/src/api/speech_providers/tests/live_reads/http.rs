#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_secret_managers::cyberark::CyberArkSecretManager;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::conjur_http::ConjurHttpTransport;
use betterlite_secret_managers::secret_read_dispatch::http_transport::TlsVerification;
use betterlite_secret_managers::secret_read_dispatch::reqwest_exchange::ReqwestExchange;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_read_dispatch::vault_http::VaultHttpTransport;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_secret_managers::vault::HashicorpSecretManager;
use tokio::time::Instant;

use super::{API_KEY_VARIABLE, AudioProvider, ELEVENLABS, EMPTY, provider_answers};

fn managed(
    system: KeyManagementSystem,
    client: SecretManagerClient,
    writer: Arc<dyn StoredKeyWriter>,
    key: &str,
) -> LiveSecrets {
    let lookup = SecretLookup::environment_only();
    *lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client,
        writer: Some(writer),
        system: Some(system),
        settings: Some(SecretManagerSettings::default()),
        hosted_keys: Some(vec![key.to_owned()]),
        access_mode: SecretAccessMode::ReadOnly,
    }));
    LiveSecrets {
        lookup: Arc::new(lookup),
        environment: Arc::default(),
    }
}

pub(in crate::api::speech_providers::tests) fn vault_secrets(
    address: SocketAddr,
    key: &str,
) -> LiveSecrets {
    let environment = BTreeMap::from([
        (String::from("HCP_VAULT_ADDR"), format!("http://{address}")),
        (String::from("HCP_VAULT_TOKEN"), String::from("test-token")),
    ]);
    let transport = VaultHttpTransport {
        exchange: Arc::new(ReqwestExchange::default()),
        tls: TlsVerification::Enabled,
    };
    let vault = Arc::new(
        HashicorpSecretManager::new(&environment, transport, Arc::new(Instant::now)).unwrap(),
    );
    managed(
        KeyManagementSystem::HashicorpVault,
        SecretManagerClient::Vault(Arc::<HashicorpSecretManager<VaultHttpTransport>>::clone(
            &vault,
        )),
        vault,
        key,
    )
}

#[tokio::test]
async fn live_uncached_vault_key() {
    let response = reply("200 OK", &[], r#"{"data":{"data":{"key":"managed"}}}"#);
    let server = serve(response, Duration::ZERO).unwrap();
    let [key, base] = ELEVENLABS;
    let secrets = vault_secrets(server.address, key);
    secrets.environment.lock().await.extend([
        (key.to_owned(), String::from("local")),
        (base.to_owned(), String::from("https://voice.test")),
    ]);
    let answers = provider_answers(AudioProvider::ElevenLabsSpeech, &EMPTY, &secrets)
        .await
        .unwrap();
    assert_eq!(
        server.finish().unwrap().line,
        format!("GET /v1/secret/data/{key} HTTP/1.1")
    );
    assert_eq!(answers[key], "managed");
    assert_eq!(answers[base], "https://voice.test");
    *secrets.lookup.manager.write().unwrap() = None;
    let local = provider_answers(AudioProvider::ElevenLabsSpeech, &EMPTY, &secrets)
        .await
        .unwrap();
    assert_eq!(local[key], "local");
}

pub(in crate::api::speech_providers::tests) fn cyberark_secrets(
    address: SocketAddr,
    key: &str,
) -> LiveSecrets {
    let environment = BTreeMap::from([
        (
            String::from("CYBERARK_API_BASE"),
            format!("http://{address}"),
        ),
        (String::from("CYBERARK_API_KEY"), String::from("test-key")),
    ]);
    let transport = ConjurHttpTransport {
        exchange: Arc::new(ReqwestExchange::default()),
    };
    let conjur = Arc::new(
        CyberArkSecretManager::new(&environment, transport, Arc::new(Instant::now)).unwrap(),
    );
    managed(
        KeyManagementSystem::Cyberark,
        SecretManagerClient::CyberArk(Arc::<CyberArkSecretManager<ConjurHttpTransport>>::clone(
            &conjur,
        )),
        conjur,
        key,
    )
}

#[tokio::test]
async fn live_uncached_cyberark_key() {
    let server = serve_each(vec![
        reply("200 OK", &[], "token"),
        reply("200 OK", &[], "managed"),
    ])
    .unwrap();
    let secrets = cyberark_secrets(server.address, API_KEY_VARIABLE);
    let answers = provider_answers(AudioProvider::Deepgram, &EMPTY, &secrets)
        .await
        .unwrap();
    let calls = server.finish().unwrap();
    assert_eq!(
        calls.last().unwrap().line,
        format!("GET /secrets/default/variable/{API_KEY_VARIABLE} HTTP/1.1")
    );
    assert_eq!(answers[API_KEY_VARIABLE], "managed");
}
