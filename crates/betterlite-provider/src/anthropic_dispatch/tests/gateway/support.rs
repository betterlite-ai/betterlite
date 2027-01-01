use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;
use tokio::time::timeout;
use url::Url;

use crate::anthropic_dispatch::Anthropic;
use crate::anthropic_dispatch::base::Surface;
use crate::anthropic_dispatch::gateway::runtime::{AnthropicRuntime, beta_config};
use crate::anthropic_dispatch::native::tests::support::wire;
use crate::operation::{ChatOperation, OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Provider;

pub(super) const MODEL: &str = "claude-3-haiku-20240307";
pub(super) const TIMEOUT: Duration = Duration::from_secs(10);

const TEST_CONFIG: &str = "litellm_settings:\n  user_url_validation: false\n";
const TEST_KEY: &str = "sk-test";

pub(crate) struct Harness {
    pub(crate) base: String,
    pub(crate) client: ProxiedClient,
    pub(crate) deployment: Deployment,
    pub(crate) server: JoinSet<Vec<wire::Recorded>>,
}

impl Harness {
    pub(crate) async fn start(answers: Vec<wire::Answer>) -> Self {
        let (base, server) = listen(answers).await;
        let client = client();
        let secrets = environment_secrets(BTreeMap::new());
        let configured = deployment(&client, &base, MODEL, TIMEOUT, secrets);
        Self {
            base,
            client,
            deployment: configured,
            server,
        }
    }

    // a deployment with no api_key and no api_base, whose runtime reads every ANTHROPIC_* name through secrets
    pub(crate) async fn live(answers: Vec<wire::Answer>, secrets: LiveSecrets) -> Self {
        let (base, server) = listen(answers).await;
        let client = client();
        let mut configured = deployment(&client, &base, MODEL, TIMEOUT, secrets);
        configured.api_base = String::new();
        configured.api_key = None;
        Self {
            base,
            client,
            deployment: configured,
            server,
        }
    }

    pub(crate) async fn requests(&mut self) -> Vec<wire::Recorded> {
        let joined = timeout(TIMEOUT, self.server.join_next())
            .await
            .expect("the loopback answers every expected request")
            .expect("the loopback task");
        joined.expect("the loopback serves every planned answer")
    }
}

pub(crate) fn prepare(
    harness: &Harness,
    operation: &OperationRequest,
) -> (Provider, PreparedRequest) {
    let provider = Provider::Anthropic(Anthropic {
        surface: Surface::Messages,
    });
    let prepared = provider
        .prepare(operation, &harness.deployment, &catalog())
        .expect("the anthropic adapter prepares chat");
    (provider, prepared)
}

pub(crate) async fn upstream(
    harness: &Harness,
    operation: OperationRequest,
) -> Result<(PreparedRequest, Upstream), OperationError> {
    let (provider, prepared) = prepare(harness, &operation);
    let upstream = provider
        .execute(&harness.client, &prepared, &harness.deployment)
        .await?;
    Ok((prepared, upstream))
}

pub(crate) async fn complete(
    harness: &Harness,
    operation: OperationRequest,
) -> Result<OperationResult, OperationError> {
    let (prepared, upstream) = upstream(harness, operation).await?;
    let provider = Provider::Anthropic(Anthropic {
        surface: Surface::Messages,
    });
    provider.decode(&prepared, upstream)
}

// LiteLLM reads extra_headers as a call kwarg; the route's body check that refuses it is B052's.
pub(crate) fn chat(body: &str) -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from(MODEL),
        request: serde_json::from_str(body).expect("the test request"),
        control: ControlOptions::default(),
    }))
}

pub(crate) fn stream(body: &str) -> OperationRequest {
    OperationRequest::Stream(Box::new(ChatOperation {
        model: String::from(MODEL),
        request: serde_json::from_str(body).expect("the test request"),
        control: ControlOptions::default(),
    }))
}

pub(super) fn deployment(
    client: &ProxiedClient,
    base: &str,
    model: &str,
    timeout: Duration,
    secrets: LiveSecrets,
) -> Deployment {
    Deployment {
        model: String::from(model),
        api_base: String::from(base),
        endpoint: Url::parse(&format!("{base}/v1/messages")).expect("the endpoint"),
        api_key: Some(SecretString::from(TEST_KEY)),
        authorization: None,
        organization: None,
        timeout,
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy: None,
        anthropic: Some(runtime(client, secrets)),
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
        aws_environment: None,
    }
}

pub(super) fn client() -> ProxiedClient {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the client")
}

fn runtime(client: &ProxiedClient, secrets: LiveSecrets) -> Arc<AnthropicRuntime> {
    let lookup = BTreeMap::from([(
        String::from("LITELLM_LOCAL_ANTHROPIC_BETA_HEADERS"),
        String::from("true"),
    )]);
    let config = ConfigLoader { lookup }
        .load(TEST_CONFIG)
        .expect("the test config loads");
    let catalog = Arc::new(ModelCatalog::default());
    Arc::new(live_runtime(&config, client, catalog, secrets))
}

pub(crate) fn live_runtime(
    config: &Config,
    client: &ProxiedClient,
    catalog: Arc<ModelCatalog>,
    secrets: LiveSecrets,
) -> AnthropicRuntime {
    let beta = Arc::new(beta_config(config, client));
    AnthropicRuntime::new(config, client, catalog, beta, secrets).expect("the anthropic runtime")
}

// no secret manager: every name reads the given map, as the setup wizard's probe reads its own
pub(crate) fn environment_secrets(environment: BTreeMap<String, String>) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

async fn listen(answers: Vec<wire::Answer>) -> (String, JoinSet<Vec<wire::Recorded>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the loopback listener");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("the loopback address")
    );
    let mut server = JoinSet::new();
    server.spawn(wire::serve(listener, answers));
    (base, server)
}

pub(super) fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}
