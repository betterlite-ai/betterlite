use betterlite_bedrock::{credentials::chain::AwsCredentialChain, invoke_events::DecoderClock};
use betterlite_config::{
    loader::ConfigLoader,
    proxy::ProxyPolicy,
    types::{Config, ProxyTrust},
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_prompts::bedrock_images::remote::{RemoteImage, TRANSPORT_LIMITS};
use betterlite_provider::{
    anthropic_dispatch::gateway::runtime::{AnthropicRuntime, LiveSources, beta_config},
    bedrock_dispatch::{
        Globals,
        runtime::{BedrockRuntime, Sources, user_urls},
    },
    prepared::deployment::Deployment,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::UNIX_EPOCH,
};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

const SOURCE: &str = "
model_list:
  - model_name: fixture
    litellm_params:
      model: bedrock/agent/ID/ALIAS
      aws_region_name: us-east-1
      aws_access_key_id: fixture-access
      aws_secret_access_key: fixture-secret
";

pub(super) fn settings() -> Result<Deployment, Box<HelperError>> {
    let environment = BTreeMap::from([("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(SOURCE)
    .or_config_error()?;
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).or_config_error()?;
    let mut client = ProxiedClient::outbound(&Arc::new(policy)).or_config_error()?;
    client.network_mock = true;
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment.clone())),
    };
    let credentials = AwsCredentialChain::from_environment(
        environment,
        &client,
        Arc::new(SecretLookup::environment_only()),
    )
    .or_config_error()?;
    let beta = Arc::new(beta_config(&config, &client));
    let catalog = Arc::new(ModelCatalog::default());
    let live = LiveSources {
        secrets,
        urls: Arc::new(config.sections.user_url_policy.clone()),
    };
    let mut shared =
        AnthropicRuntime::new(&config, &client, catalog, beta, live).or_config_error()?;
    shared.bedrock = Some(runtime(config, client, credentials));
    let mut deployment = Deployment::from_params(serde_json::from_str(r#"{"model":"fixture"}"#)?)
        .or_config_error()?;
    deployment.api_base.clear();
    deployment.model_id = Some("fixture".to_owned());
    deployment.anthropic = Some(Arc::new(shared));
    Ok(deployment)
}

fn runtime(
    config: Config,
    client: ProxiedClient,
    credentials: AwsCredentialChain,
) -> BedrockRuntime {
    let urls = user_urls(&config);
    let sections = config.sections;
    BedrockRuntime {
        environment: BTreeMap::new(),
        catalog: CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        sources: Sources {
            clock: DecoderClock {
                next_id: Uuid::nil,
                now: || 0,
            },
            now: || UNIX_EPOCH,
        },
        policy: None,
        drops: sections.drop_params,
        ids: vec!["fixture".to_owned()],
        settings: sections.bedrock_settings,
        endpoints: sections.bedrock_aws_endpoints,
        legacy: sections.bedrock_legacy_models,
        invoke: sections.bedrock_invoke_request,
        converse: sections.bedrock_converse_messages,
        platform: sections.claude_platform_inputs,
        credentials,
        remote: RemoteImage {
            client,
            urls,
            deadline: TRANSPORT_LIMITS.read_timeout,
            max_download_size_mb: sections.image_url_download.max_download_size_mb,
        },
        globals: Globals::default(),
    }
}
