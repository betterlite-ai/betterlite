#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve_each};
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

pub(in crate::api::speech_providers::tests) enum Store {
    Vault,
    CyberArk,
}

pub(in crate::api::speech_providers::tests) struct Lookup {
    server: Serving<Vec<Request>>,
    expected: Vec<String>,
}

impl Lookup {
    pub(in crate::api::speech_providers::tests) fn assert_read(self) {
        let calls = self.server.finish().unwrap();
        let lines: Vec<_> = calls.into_iter().map(|request| request.line).collect();
        assert_eq!(lines, self.expected);
    }
}

impl Store {
    pub(in crate::api::speech_providers::tests) fn start(self, key: &str) -> (LiveSecrets, Lookup) {
        let (answers, expected) = match self {
            Self::Vault => (
                vec![reply(
                    "200 OK",
                    &[],
                    r#"{"data":{"data":{"key":"managed"}}}"#,
                )],
                vec![format!("GET /v1/secret/data/{key} HTTP/1.1")],
            ),
            Self::CyberArk => (
                vec![
                    reply("200 OK", &[], "token"),
                    reply("200 OK", &[], "managed"),
                ],
                vec![
                    String::from("POST /authn/default/admin/authenticate HTTP/1.1"),
                    format!("GET /secrets/default/variable/{key} HTTP/1.1"),
                ],
            ),
        };
        let server = serve_each(answers).unwrap();
        let (base, credential, value) = match self {
            Self::Vault => ("HCP_VAULT_ADDR", "HCP_VAULT_TOKEN", "test-token"),
            Self::CyberArk => ("CYBERARK_API_BASE", "CYBERARK_API_KEY", "test-key"),
        };
        let environment = BTreeMap::from([
            (base.to_owned(), format!("http://{}", server.address)),
            (credential.to_owned(), value.to_owned()),
        ]);
        let secrets = self.secrets(&environment, key);
        (secrets, Lookup { server, expected })
    }

    fn secrets(self, environment: &BTreeMap<String, String>, key: &str) -> LiveSecrets {
        let exchange = Arc::new(ReqwestExchange::default());
        let clock = Arc::new(Instant::now);
        match self {
            Self::Vault => {
                let transport = VaultHttpTransport {
                    exchange,
                    tls: TlsVerification::Enabled,
                };
                let vault =
                    Arc::new(HashicorpSecretManager::new(environment, transport, clock).unwrap());
                let writer = Arc::clone(&vault);
                managed(
                    KeyManagementSystem::HashicorpVault,
                    SecretManagerClient::Vault(vault),
                    writer,
                    key,
                )
            }
            Self::CyberArk => {
                let transport = ConjurHttpTransport { exchange };
                let conjur =
                    Arc::new(CyberArkSecretManager::new(environment, transport, clock).unwrap());
                let writer = Arc::clone(&conjur);
                managed(
                    KeyManagementSystem::Cyberark,
                    SecretManagerClient::CyberArk(conjur),
                    writer,
                    key,
                )
            }
        }
    }
}

#[tokio::test]
async fn live_uncached_vault_key() {
    let [key, base] = ELEVENLABS;
    let (secrets, lookup) = Store::Vault.start(key);
    secrets.environment.lock().await.extend([
        (key.to_owned(), String::from("local")),
        (base.to_owned(), String::from("https://voice.test")),
    ]);
    let answers = provider_answers(AudioProvider::ElevenLabsSpeech, &EMPTY, &secrets)
        .await
        .unwrap();
    lookup.assert_read();
    assert_eq!(answers[key], "managed");
    assert_eq!(answers[base], "https://voice.test");
    *secrets.lookup.manager.write().unwrap() = None;
    let local = provider_answers(AudioProvider::ElevenLabsSpeech, &EMPTY, &secrets)
        .await
        .unwrap();
    assert_eq!(local[key], "local");
}

#[tokio::test]
async fn live_uncached_cyberark_key() {
    let (secrets, lookup) = Store::CyberArk.start(API_KEY_VARIABLE);
    let answers = provider_answers(AudioProvider::Deepgram, &EMPTY, &secrets)
        .await
        .unwrap();
    lookup.assert_read();
    assert_eq!(answers[API_KEY_VARIABLE], "managed");
}
