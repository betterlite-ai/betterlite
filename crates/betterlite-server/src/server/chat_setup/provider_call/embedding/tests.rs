#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::redis_cloud_auth::azure_runtime::ThreadScheduler;
use crate::state::{
    ServerState,
    azure_runtime::{ClockedHost, EmbeddingGrants, Sdk, sdk_token},
};
use betterlite_azure::azure_arc_identity::{
    ArcHost, ArcPlatform, ArcTransport, MetadataRequest, MetadataResponse,
};
use betterlite_azure::azure_certificate::{assertion::IdSource, credential::FileReader};
use betterlite_azure::azure_client_secret::transport::{self, HttpMethod, HttpReply};
use betterlite_azure::azure_default_chain::{
    chain::{Chain, ChainName, Link, LinkInner},
    grant::{ChainToken, Grant, LinkError},
    provider::ProviderInner,
};
use betterlite_azure::azure_hosted_identity::request::{
    HostedRequest, HostedResponse, HostedTransport,
};
use betterlite_azure::azure_managed_identity::imds::ImdsTransport;
use betterlite_azure::azure_managed_identity::runtime::{Scheduler, TokenFiles};
use betterlite_azure::azure_username_password::transport as password;
use betterlite_azure::oidc_exchange::transport as oidc;
use tokio::runtime::Handle;

use betterlite_config::loader::ConfigLoader;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::prepared::deployment::Deployment;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};

use crate::server::chat_setup::chat_executor;

use super::studio_embedding_settings;

const GEMINI_EMBEDDING: &str =
    "model_list:\n  - model_name: g\n    litellm_params:\n      model: gemini/text-embedding-004\n";

fn gemini_embedding(
    environment: &BTreeMap<String, String>,
    litellm_settings: Option<&str>,
    params: &str,
) -> (ChatExecutor, Deployment) {
    let settings =
        litellm_settings.map_or_else(String::new, |text| format!("litellm_settings:\n{text}"));
    let source = format!("{settings}{GEMINI_EMBEDDING}{params}");
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&config, environment, StdRng::seed_from_u64(3)).unwrap();
    let inputs = Deployment::from_chat(&executor.deployments[0]);
    (executor, inputs)
}

// main.py's gemini embedding key: the explicit key, GOOGLE_API_KEY or GEMINI_API_KEY, litellm.api_key
#[test]
fn a_gemini_embedding_takes_the_google_key_before_the_gemini_key_and_the_environment_base() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::from("google-key")),
        (String::from("GEMINI_API_KEY"), String::from("gemini-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    assert!(inputs.api_key.is_none());
    assert!(inputs.api_base.is_empty());
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("google-key")
    );
    assert_eq!(inputs.api_base, "https://env.example");
}

#[test]
fn a_gemini_embedding_falls_back_to_the_gemini_key() {
    let environment =
        BTreeMap::from([(String::from("GEMINI_API_KEY"), String::from("gemini-key"))]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("gemini-key")
    );
}

// litellm_settings.api_key is litellm.api_key, the last key before the Studio call fails
#[test]
fn a_gemini_embedding_takes_litellm_settings_api_key_without_an_environment_key() {
    let environment = BTreeMap::new();
    let (executor, mut inputs) =
        gemini_embedding(&environment, Some("  api_key: settings-key\n"), "");
    assert!(inputs.api_key.is_none());
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("settings-key")
    );
}

// the deployment's own api_base is first in main.py's chain, so the environment base never overwrites it
#[test]
fn an_explicit_deployment_base_beats_the_environment_base() {
    let environment = BTreeMap::from([
        (String::from("GEMINI_API_KEY"), String::from("gemini-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(
        &environment,
        None,
        "      api_base: https://deployment.example\n",
    );
    assert_eq!(inputs.api_base, "https://deployment.example");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(inputs.api_base, "https://deployment.example");
}

#[test]
fn studio_embeddings_ignore_palm_and_empty_environment_keys() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::new()),
        (String::from("GEMINI_API_KEY"), String::new()),
        (String::from("PALM_API_KEY"), String::from("palm-key")),
    ]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert!(inputs.api_key.is_none());
}

#[test]
fn studio_embeddings_keep_the_explicit_key_and_prefer_the_settings_base() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::from("google-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(
        &environment,
        Some("  api_base: https://settings.example\n"),
        "      api_key: deployed-key\n",
    );
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("deployed-key")
    );
    assert_eq!(inputs.api_base, "https://settings.example");
}

#[derive(Default)]
pub(crate) struct IdentityEndpoint {
    pub(crate) delays: Mutex<Vec<Duration>>,
    pub(crate) imds_timeouts: Mutex<Vec<Duration>>,
    pub(crate) slow_imds: AtomicBool,
    pub(crate) exchanges: Mutex<Vec<String>>,
    pub(crate) exchange_clock_reads: AtomicUsize,
    pub(crate) clock_reads: AtomicUsize,
    pub(crate) issued_ids: AtomicUsize,
    pub(crate) certificate_reads: AtomicUsize,
    pub(crate) workload_reads: AtomicUsize,
    pub(crate) now: AtomicU32,
    pub(crate) posts: AtomicUsize,
    pub(crate) wait: Mutex<Option<mpsc::Receiver<()>>>,
}

struct FixtureHost(BTreeMap<String, String>);
impl ArcHost for FixtureHost {
    fn platform(&self) -> ArcPlatform {
        ArcPlatform::Linux
    }
    fn environment(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }
    fn program_data(&self) -> String {
        "fixture-data".to_owned()
    }
    fn program_files(&self) -> String {
        "fixture-programs".to_owned()
    }
    fn file_size(&self, path: &str) -> io::Result<u64> {
        match path {
            "/opt/azcmagent/bin/himds" => Err(io::Error::from(io::ErrorKind::NotFound)),
            "/var/opt/azcmagent/tokens/fixture.key" => Ok(6),
            _ => panic!("unexpected file access"),
        }
    }
    fn read_text(&self, path: &str) -> io::Result<String> {
        assert_eq!(path, "/var/opt/azcmagent/tokens/fixture.key");
        Ok("secret".to_owned())
    }
    fn now_unix_seconds(&self) -> i64 {
        panic!("the injected clock must supply Arc time")
    }
}

#[test]
fn arc_delegates_host_paths_and_uses_the_grant_clock() {
    let clock = IdentityEndpoint::default();
    clock.now.store(42, Ordering::SeqCst);
    let environment = BTreeMap::from([("IDENTITY_ENDPOINT".to_owned(), "arc".to_owned())]);
    let host = ClockedHost(Box::new(FixtureHost(environment)), &clock);
    assert_eq!(host.platform(), ArcPlatform::Linux);
    assert_eq!(
        host.environment("IDENTITY_ENDPOINT").as_deref(),
        Some("arc")
    );
    assert_eq!(host.program_data(), "fixture-data");
    assert_eq!(host.program_files(), "fixture-programs");
    assert_eq!(host.now_unix_seconds(), 42);
    let key_path = "/var/opt/azcmagent/tokens/fixture.key";
    assert_eq!(host.file_size(key_path).unwrap(), 6);
    assert_eq!(host.read_text(key_path).unwrap(), "secret");
}

const CERTIFICATES: &[(&str, &[u8])] = &[
    ("invalid", b"invalid"),
    (
        "encrypted",
        include_bytes!(
            "../../../../../../betterlite-azure/src/azure_certificate/tests/fixtures/rsa_encrypted.pem"
        ),
    ),
    (
        "plain",
        include_bytes!(
            "../../../../../../betterlite-azure/src/azure_certificate/tests/fixtures/rsa_pkcs8.pem"
        ),
    ),
];
const WORKLOAD_FILES: &[(&str, &[u8])] = &[
    ("workload-file", b"workload"),
    ("rejected-file", b"private-assertion"),
];

fn read_fixture(reads: &AtomicUsize, path: &str, files: &[(&str, &[u8])]) -> io::Result<Vec<u8>> {
    reads.fetch_add(1, Ordering::SeqCst);
    let Some((_, bytes)) = files.iter().find(|(name, _)| *name == path) else {
        assert_eq!(path, "missing");
        return Err(io::Error::from(io::ErrorKind::NotFound));
    };
    Ok(bytes.to_vec())
}

impl FileReader for IdentityEndpoint {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        read_fixture(&self.certificate_reads, path, CERTIFICATES)
    }
}
impl TokenFiles for IdentityEndpoint {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        read_fixture(&self.workload_reads, path, WORKLOAD_FILES)
    }
}
impl IdSource for IdentityEndpoint {
    fn next_id(&self) -> String {
        self.issued_ids.fetch_add(1, Ordering::SeqCst);
        "fixture-id".to_owned()
    }
}
impl Scheduler for IdentityEndpoint {
    fn sleep(&self, delay: Duration) {
        self.delays.lock().unwrap().push(delay);
        if self.slow_imds.load(Ordering::SeqCst) {
            assert!(delay <= Duration::from_millis(500));
            ThreadScheduler {
                runtime: Handle::current(),
            }
            .sleep(delay);
        }
    }
}

#[derive(Clone, Copy)]
enum MetadataProtocol {
    Arc,
    Imds,
}

impl IdentityEndpoint {
    fn metadata_reply(
        &self,
        protocol: MetadataProtocol,
        request: &MetadataRequest,
    ) -> MetadataResponse {
        let first = self.posts.fetch_add(1, Ordering::SeqCst) == 0;
        let (status, header, token) = match protocol {
            MetadataProtocol::Arc => {
                assert_eq!(request.url, "http://arc.test/token");
                if !first {
                    assert_eq!(request.headers[1].1.expose_secret(), "Basic secret");
                }
                let challenge = ("WWW-Authenticate", "Basic realm=fixture.key");
                (401, challenge, "arc-token")
            }
            MetadataProtocol::Imds => {
                assert_eq!(request.headers[0].1.expose_secret(), "fixture-id");
                self.imds_timeouts.lock().unwrap().push(request.timeout);
                let delay = if self.slow_imds.load(Ordering::SeqCst) {
                    "86400"
                } else {
                    "3"
                };
                (429, ("Retry-After", delay), "imds-token")
            }
        };
        if first {
            return MetadataResponse {
                status,
                headers: vec![(header.0.to_owned(), header.1.to_owned())],
                body: SecretString::from(""),
            };
        }
        let body = format!(r#"{{"access_token":"{token}","expires_in":3600}}"#);
        MetadataResponse {
            status: 200,
            headers: Vec::new(),
            body: SecretString::from(body),
        }
    }
}

impl ArcTransport for IdentityEndpoint {
    fn get(&self, request: &MetadataRequest) -> io::Result<MetadataResponse> {
        Ok(self.metadata_reply(MetadataProtocol::Arc, request))
    }
}
impl ImdsTransport for IdentityEndpoint {
    fn get(&self, request: &MetadataRequest) -> io::Result<MetadataResponse> {
        Ok(self.metadata_reply(MetadataProtocol::Imds, request))
    }
}

impl HostedTransport for IdentityEndpoint {
    fn send(&self, request: &HostedRequest) -> io::Result<HostedResponse> {
        self.posts.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.url, "http://hosted.test/token");
        assert_eq!(request.headers[0].0, "X-IDENTITY-HEADER");
        assert_eq!(request.headers[0].1.expose_secret(), "hosted-header");
        Ok(HostedResponse {
            content_type: Some("application/json".to_owned()),
            body: SecretString::from(r#"{"access_token":"hosted-token","expires_on":3600}"#),
        })
    }
}

impl transport::Clock for IdentityEndpoint {
    fn now_unix_seconds(&self) -> i64 {
        self.clock_reads.fetch_add(1, Ordering::SeqCst);
        i64::from(self.now.load(Ordering::SeqCst))
    }
}
impl oidc::Clock for IdentityEndpoint {
    fn now_unix_seconds(&self) -> f64 {
        self.exchange_clock_reads.fetch_add(1, Ordering::SeqCst);
        f64::from(self.now.load(Ordering::SeqCst))
    }
}

fn discovery(tenant: &str) -> HttpReply {
    let base = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0");
    let endpoints = format!(
        r#"{{"authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token"}}"#
    );
    HttpReply {
        status: 200,
        body: SecretString::from(endpoints),
    }
}

impl transport::Transport for IdentityEndpoint {
    fn send(&self, request: &transport::HttpRequest) -> io::Result<HttpReply> {
        if request.method == HttpMethod::Get {
            assert!(request.url.contains("/tenant/"));
            return Ok(discovery("tenant"));
        }
        let fields: BTreeMap<_, _> = request.form.iter().cloned().collect();
        assert_eq!(fields["client_id"], "client");
        assert_eq!(fields["scope"], "custom");
        assert_eq!(fields["grant_type"], "client_credentials");
        if let Some(assertion) = fields.get("client_assertion") {
            assert_eq!(assertion.split('.').count(), 3);
            assert!(!fields.contains_key("client_secret"));
            self.posts.fetch_add(1, Ordering::SeqCst);
            return Ok(HttpReply {
                status: 200,
                body: SecretString::from(
                    r#"{"access_token":"certificate-token","expires_in":3600}"#,
                ),
            });
        }
        let token = match fields["client_secret"].as_str() {
            "private-secret" => "first",
            "other-secret" => "second",
            _ => panic!("unexpected principal"),
        };
        let index = self.posts.fetch_add(1, Ordering::SeqCst);
        let gate = self.wait.lock().unwrap().take();
        if let Some(receiver) = gate {
            receiver.recv_timeout(Duration::from_secs(8)).unwrap();
        }
        let body = format!(r#"{{"access_token":"{token}-{index}","expires_in":3600}}"#);
        Ok(HttpReply {
            status: 200,
            body: SecretString::from(body),
        })
    }
}

impl password::Transport for IdentityEndpoint {
    fn send(&self, request: &password::HttpRequest) -> io::Result<HttpReply> {
        if request.url.contains("/.well-known/") {
            assert!(request.url.contains("/organizations/"));
            return Ok(discovery("organizations"));
        }
        if request.url.contains("/userrealm/") {
            return Ok(HttpReply {
                status: 200,
                body: SecretString::from(r#"{"account_type":"Managed"}"#),
            });
        }
        assert!(request.url.ends_with("/organizations/oauth2/v2.0/token"));
        let fields: BTreeMap<_, _> = request.form.iter().cloned().collect();
        assert_eq!(fields["grant_type"], "password");
        assert_eq!(fields["client_id"], "client");
        assert_eq!(fields["username"], "user");
        assert_eq!(fields["password"], "password");
        assert_eq!(fields["scope"], "custom offline_access openid profile");
        self.posts.fetch_add(1, Ordering::SeqCst);
        let body = r#"{"access_token":"password-token","expires_in":3600,"id_token_claims":{"aud":"client","iss":"https://login.microsoftonline.com/tenant/v2.0","sub":"subject","tid":"tenant","preferred_username":"user@example.com"},"client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9"}"#;
        Ok(HttpReply {
            status: 200,
            body: SecretString::from(body),
        })
    }
}

impl oidc::Transport for IdentityEndpoint {
    fn post_form(&self, url: &str, form: &[(String, SecretString)]) -> io::Result<oidc::HttpReply> {
        assert!(url.ends_with("/tenant/oauth2/v2.0/token"));
        self.exchanges.lock().unwrap().push(url.to_owned());
        let fields: BTreeMap<_, _> = form
            .iter()
            .map(|(key, value)| (key.as_str(), value.expose_secret()))
            .collect();
        assert_eq!(fields["client_id"], "client");
        assert_eq!(fields["scope"], "custom");
        let index = self.posts.fetch_add(1, Ordering::SeqCst);
        let assertion = fields["client_assertion"];
        if assertion == "private-assertion" {
            return Ok(oidc::HttpReply {
                status: 400,
                body: SecretString::from(format!("invalid assertion {assertion}")),
            });
        }
        if assertion == "refused" {
            return Ok(oidc::HttpReply {
                status: 429,
                body: SecretString::from("private-secret"),
            });
        }
        let body = format!(r#"{{"access_token":"{assertion}-{index}","expires_in":3600}}"#);
        Ok(oidc::HttpReply {
            status: 200,
            body: SecretString::from(body),
        })
    }
}

pub(crate) fn mock_grants(
    state: &ServerState,
    endpoint: &Arc<IdentityEndpoint>,
) -> Arc<EmbeddingGrants> {
    let http = Arc::clone(endpoint);
    let sdk = Sdk {
        host: |environment| Box::new(FixtureHost(environment)),
        files: Arc::<IdentityEndpoint>::clone(endpoint),
        tokens: Arc::<IdentityEndpoint>::clone(endpoint),
        scheduler: Arc::<IdentityEndpoint>::clone(endpoint),
        ids: Arc::<IdentityEndpoint>::clone(endpoint),
    };
    let grants = EmbeddingGrants::new(state, http, Arc::clone(endpoint), sdk).unwrap();
    Arc::new(grants)
}

struct GrantResult(Result<ChainToken, LinkError>);
impl Grant for GrantResult {
    fn token(&self) -> Result<ChainToken, LinkError> {
        self.0.clone()
    }
}

#[rstest]
#[case::unavailable(LinkError::Unavailable("private".to_owned()), Some("fallback"))]
#[case::authentication(LinkError::Authentication("private".to_owned()), None)]
fn sdk_chain_stops_on_authentication_failure(
    #[case] error: LinkError,
    #[case] expected: Option<&str>,
) {
    let fallback = ChainToken {
        token: SecretString::from("fallback"),
        expires_on: None,
        token_type: None,
        refresh_on: None,
    };
    let chain = Chain {
        name: ChainName::DefaultAzureCredential,
        links: vec![
            Link::Environment(LinkInner::Ready(GrantResult(Err(error)))),
            Link::ManagedIdentity(GrantResult(Ok(fallback))),
        ],
        warnings: Vec::new(),
    };
    let selected = sdk_token(ProviderInner::Chain(chain));
    assert_eq!(selected.as_ref().map(ExposeSecret::expose_secret), expected);
}
