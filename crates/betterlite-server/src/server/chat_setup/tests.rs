#![cfg(test)]

mod tls;
mod url_policy;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_config::sections::mock_response::MockResponse;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as ProviderRequest;
use betterlite_http_fixture::server::serve;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{
    ChatDeployment, DeploymentError, OpenAiDefaults, Provider,
};
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::completion_chat_bridge::{ChatEndpoint, chat_endpoint};
use betterlite_provider::bedrock_dispatch::runtime::chat_deployment_id;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use secrecy::ExposeSecret;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::server::application;
use crate::server::chat_setup::entry::RowInputs;
use crate::server::shared_state::shared_from_process;
use crate::state::azure_runtime;

use self::tls::{serve_tls, server_identity};
use super::{ChatSetupError, chat_executor, chat_executor_over};

mod row_resolution;

#[test]
fn row_live_and_startup_share_custom_provider_names() {
    let yaml = "model_list:\n  - model_name: custom\n    litellm_params:\n      model: my-llm/my-model\nlitellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: handlers.instance}\n";
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let rows = RowInputs::new(
        &config,
        environment,
        Arc::clone(&chat.model_cost),
        Arc::new(azure_runtime::build(&config)),
    );
    let mut live = config.model_list[0].clone();
    live.model_info.id = Some("new-id".to_owned());
    let params = serde_json::from_str(r#"{"model":"my-llm/my-model","drop_params":true}"#).unwrap();
    let resolved = rows.resolve(&live, &params).unwrap();
    assert_eq!(resolved.provider, chat.deployments[0].provider);
    assert_eq!(resolved.model_id, "new-id");
    assert_eq!(resolved.drop_policy.drop_params, Some(true));
    assert_eq!(chat.deployments[0].drop_policy.drop_params, None);
}

#[test]
fn row_only_a_bedrock_entry_without_an_id_uses_the_indexed_aws_settings() {
    let yaml = "model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o}
  - model_name: aws
    litellm_params: {model: bedrock/m, aws_region_name: us-east-1}
  - model_name: named
    model_info: {id: fixed}
    litellm_params: {model: bedrock/m, aws_region_name: us-west-2}
";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let defaults = OpenAiDefaults::default();
    let plain = ChatDeployment::resolve(&config.model_list[0], &defaults).unwrap();
    let bedrock = ChatDeployment::resolve(&config.model_list[1], &defaults).unwrap();
    assert_eq!(chat.deployments[0].model_id, plain.model_id);
    assert_eq!(
        chat.deployments[1].model_id,
        chat_deployment_id(&config, 1, &bedrock)
    );
    assert_eq!(chat.deployments[2].model_id, "fixed");
}

fn tls_acceptor() -> TlsAcceptor {
    let (certificate, private_key) = server_identity();
    let origin = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], private_key)
        .unwrap();
    TlsAcceptor::from(Arc::new(origin))
}

#[tokio::test]
async fn row_routed_tls_uses_the_generated_deployments_client() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let yaml = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, api_base: 'https://{address}/v1', api_key: k, ssl_verify: false}}\n"
    );
    let state = state_from(&yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let acceptor = tls_acceptor();
    let handle = logging(0.0);
    let call = router.acompletion(chat_request(), Some(&handle), None);
    let (_served, answer) = tokio::join!(serve_tls(&listener, &acceptor), call);
    answer.unwrap();
    let logged = handle.state.lock().unwrap();
    let id = model_info_id(&logged.litellm_params).unwrap();
    assert!(state.executor.client.deployments.contains_key(id));
}

const ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"u","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;

#[rstest]
#[case::a_deployment_ssl_verify_reaches_its_client("      ssl_verify: false\n", "ok")]
#[case::a_deployment_without_ssl_verify_keeps_verification("", "could not be reached")]
#[tokio::test]
async fn http_pool_tests_behavior(#[case] verify: &str, #[case] expected: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let yaml = format!(
        "model_list:\n  - model_name: g\n    litellm_params:\n      model: openai/up\n      api_key: k\n      api_base: https://127.0.0.1:{port}/v1\n{verify}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let acceptor = tls_acceptor();
    let request = ChatRequest::parse(br#"{"messages":[]}"#).unwrap();
    let deployment = chat.deployments.first().unwrap();
    let (_served, answered) = tokio::join!(
        serve_tls(&listener, &acceptor),
        chat.send(deployment, &request)
    );
    let observed = answered.map_or_else(|error| error.to_string(), |_outcome| "ok".to_owned());
    assert!(observed.contains(expected), "{observed}");
}

#[rstest]
#[case::a_declared_custom_provider_serves_a_bare_model(
    "      model: vendor-model\n      custom_llm_provider: openai\n      api_key: k\n",
    "vendor-model"
)]
#[case::the_bundled_catalog_resolves_a_bare_openai_model(
    "      model: gpt-4o\n      api_key: k\n",
    "gpt-4o"
)]
fn provider_resolution_tests_behavior(#[case] params: &str, #[case] expected: &str) {
    let yaml = format!("model_list:\n  - model_name: g\n    litellm_params:\n{params}");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let deployment = chat.deployments.first().unwrap();
    assert_eq!(
        deployment.provider,
        Provider::OpenAi {
            model: expected.to_owned()
        }
    );
}

#[test]
fn a_deployments_reasoning_effort_reaches_its_chat_deployment() {
    let yaml = "\
model_list:
  - model_name: plain
    litellm_params:
      model: openai/plain
      api_key: k
  - model_name: effort
    litellm_params:
      model: openai/effort
      api_key: k
      reasoning_effort: low
";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [plain, effort] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    assert_eq!(plain.request_params, DeploymentRequestParams::default());
    assert_eq!(
        effort.request_params.reasoning_effort.as_deref(),
        Some("low")
    );
}

#[test]
fn row_request_parameters_distinguish_generated_ids() {
    let yaml = "model_list:\n  - model_name: effort\n    litellm_params: {model: openai/effort, api_key: k}\n  - model_name: effort\n    litellm_params: {model: openai/effort, api_key: k, reasoning_effort: low}\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [plain, effort] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    // LiteLLM's generate_model_id hashes every litellm_params key and value, so its two ids differ
    assert_ne!(plain.model_id, effort.model_id);
}

#[test]
fn a_deployment_no_provider_places_fails_setup_with_the_resolution_error() {
    let yaml =
        "model_list:\n  - model_name: g\n    litellm_params:\n      model: not-a-known-model\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let result = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1));
    assert!(matches!(
        result,
        Err(ChatSetupError::Deployment {
            source: DeploymentError::Resolution { .. }
        })
    ));
}

#[test]
fn a_bedrock_mantle_deployment_still_starts_as_unsupported() {
    let yaml = "model_list:\n  - model_name: m\n    litellm_params:\n      model: bedrock_mantle/openai.gpt-oss-120b\n  - model_name: g\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: k\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [mantle, openai] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    assert!(matches!(mantle.provider, Provider::Unsupported { .. }));
    assert!(matches!(openai.provider, Provider::OpenAi { .. }));
}

#[test]
fn a_declared_provider_goes_back_on_the_model_once() {
    let yaml = "model_list:\n  - model_name: bare\n    litellm_params:\n      model: luminous-base-control\n      custom_llm_provider: aleph_alpha\n      api_key: k\n      api_base: https://api.aleph-alpha.com/complete\n  - model_name: prefixed\n    litellm_params:\n      model: aleph_alpha/luminous-base-control\n      custom_llm_provider: aleph_alpha\n      api_key: k\n      api_base: https://api.aleph-alpha.com/complete\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [bare, prefixed] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    let expected = Provider::Unsupported {
        model: String::from("aleph_alpha/luminous-base-control"),
    };
    assert_eq!(bare.provider, expected);
    assert_eq!(prefixed.provider, expected);
}

#[test]
fn a_non_openai_deployment_takes_only_its_own_provider_credentials() {
    let yaml = "model_list:\n  - model_name: g\n    litellm_params:\n      model: groq/llama\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let environment = BTreeMap::from([("GROQ_API_KEY".to_owned(), "groq-secret".to_owned())]);
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let deployment = chat.deployments.first().unwrap();
    assert!(matches!(deployment.provider, Provider::Unsupported { .. }));
    assert_eq!(
        deployment.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("groq-secret")
    );
    assert_eq!(deployment.api_base, "https://api.groq.com/openai/v1");
    assert!(deployment.organization.is_none());
}

// get_llm_provider fills a jina_ai deployment's base from its own defaults, never from the OpenAI chain
#[rstest]
#[case::cohere("cohere/command-r", "", "", None)]
#[case::cohere_chat("cohere_chat/v2/command-r", "", "", None)]
#[case::voyage("voyage/voyage-3", "", "", None)]
#[case::jina_ai("jina_ai/jina-embeddings-v3", "", "https://api.jina.ai/v1", None)]
#[case::infinity("infinity/bge-small", "", "", None)]
#[case::own_base_kept(
    "cohere/command-r",
    "      api_base: https://cohere.example\n      api_key: own-key\n",
    "https://cohere.example",
    Some("own-key")
)]
fn family_deployments_keep_their_own_credentials(
    #[case] model: &str,
    #[case] own: &str,
    #[case] expected_base: &str,
    #[case] expected_key: Option<&str>,
) {
    let yaml =
        format!("model_list:\n  - model_name: g\n    litellm_params:\n      model: {model}\n{own}");
    let environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "openai-env-key".to_owned()),
        (
            "OPENAI_API_BASE".to_owned(),
            "http://openai-env/v1".to_owned(),
        ),
        ("OPENAI_ORGANIZATION".to_owned(), "org-env".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&yaml)
    .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let deployment = chat.deployments.first().unwrap();
    assert!(matches!(deployment.provider, Provider::Unsupported { .. }));
    assert_eq!(deployment.api_base, expected_base);
    assert_eq!(
        deployment.api_key.as_ref().map(ExposeSecret::expose_secret),
        expected_key
    );
    assert!(deployment.organization.is_none());
    assert!(deployment.authorization.is_none());
}

const CHAIN_BASE: &str = "http://chain-user:chain-pass@openai-env/v1";

// litellm_settings.openai_key, OPENAI_API_KEY, OPENAI_API_BASE with userinfo and OPENAI_ORGANIZATION, all set at once
fn openai_chain_deployment(params: &str) -> ChatDeployment {
    let yaml = format!(
        "litellm_settings:\n  openai_key: litellm-openai-key\nmodel_list:\n  - model_name: g\n    litellm_params:\n{params}"
    );
    let environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "env-openai-key".to_owned()),
        ("OPENAI_API_BASE".to_owned(), CHAIN_BASE.to_owned()),
        ("OPENAI_ORGANIZATION".to_owned(), "org-env".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&yaml)
    .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    chat.deployments.first().unwrap().clone()
}

#[rstest]
#[case::azure("azure/m", "", None)]
#[case::azure_text("azure_text/m", "", None)]
#[case::azure_ai("azure_ai/m", "", None)]
#[case::anthropic("anthropic/m", "", None)]
#[case::anthropic_text("anthropic_text/m", "", None)]
// _complete_aiohttp_openai has its own OpenAI base and key fallbacks, without the organization or HTTPX Basic auth.
#[case::aiohttp_openai("aiohttp_openai/m", CHAIN_BASE, Some("litellm-openai-key"))]
#[case::bedrock("bedrock/m", "", None)]
#[case::vertex_ai("vertex_ai/m", "", None)]
#[case::vertex_ai_beta("vertex_ai_beta/m", "", None)]
#[case::gemini("gemini/m", "", None)]
#[case::xai("xai/m", "https://api.x.ai/v1", None)]
#[case::mistral("mistral/m", "https://api.mistral.ai/v1", None)]
#[case::codestral("codestral/m", "https://codestral.mistral.ai/v1", None)]
#[case::perplexity("perplexity/m", "https://api.perplexity.ai", None)]
fn a_routed_provider_outside_the_openai_chain_starts_without_its_values(
    #[case] model: &str,
    #[case] api_base: &str,
    #[case] api_key: Option<&str>,
) {
    let deployment = openai_chain_deployment(&format!("      model: {model}\n"));
    assert_eq!(deployment.api_base, api_base);
    assert_eq!(
        deployment.api_key.as_ref().map(ExposeSecret::expose_secret),
        api_key
    );
    assert!(deployment.organization.is_none());
    assert!(deployment.authorization.is_none());
    assert_eq!(
        deployment
            .credential()
            .as_ref()
            .map(ExposeSecret::expose_secret),
        api_key.map(|key| format!("Bearer {key}")).as_deref()
    );
}

#[test]
fn an_openai_deployment_still_starts_with_the_openai_chain() {
    let deployment = openai_chain_deployment("      model: openai/m\n");
    assert_eq!(deployment.api_base, "http://openai-env/v1");
    assert_eq!(
        deployment.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("litellm-openai-key")
    );
    assert_eq!(
        deployment
            .credential()
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("Basic Y2hhaW4tdXNlcjpjaGFpbi1wYXNz")
    );
    assert_eq!(deployment.organization.as_deref(), Some("org-env"));
}

// _complete_custom_openai and the OpenAI embedding branch send OPENAI_ORGANIZATION to a litellm_proxy deployment too
#[test]
fn a_litellm_proxy_deployment_keeps_the_openai_organization() {
    let deployment = openai_chain_deployment(
        "      model: litellm_proxy/m\n      api_key: own-key\n      api_base: https://proxy.example\n",
    );
    assert_eq!(deployment.api_base, "https://proxy.example");
    assert_eq!(
        deployment.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("own-key")
    );
    assert_eq!(deployment.organization.as_deref(), Some("org-env"));
}

// The module key comes from one GlobalCredentials::from over the config, ahead of the provider's environment variable.
#[rstest]
#[case::lemonade(
    "  lemonade_key: cfg-key\n",
    "      model: lemonade/lm\n",
    "LEMONADE_API_KEY",
    "cfg-key"
)]
#[case::xai(
    "  xai_key: cfg-key\n",
    "      model: xai/lm\n",
    "XAI_API_KEY",
    "cfg-key"
)]
#[case::inception(
    "  inception_key: cfg-key\n",
    "      model: inception/lm\n",
    "INCEPTION_API_KEY",
    "cfg-key"
)]
#[case::lemonade_own_base(
    "  lemonade_key: cfg-key\n",
    "      model: lemonade/lm\n      api_base: http://lemonade.example/api/v1\n",
    "LEMONADE_API_KEY",
    "lemonade"
)]
fn module_key_beats_env_key(
    #[case] settings: &str,
    #[case] params: &str,
    #[case] env_var: &str,
    #[case] expected: &str,
) {
    let yaml = format!(
        "litellm_settings:\n{settings}model_list:\n  - model_name: g\n    litellm_params:\n{params}"
    );
    let environment = BTreeMap::from([(env_var.to_owned(), String::from("env-key"))]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&yaml)
    .expect("config");
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).expect("executor");
    let deployment = chat.deployments.first().expect("the deployment");
    assert_eq!(
        deployment.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some(expected)
    );
}

// B10006's seam gives the deployments without their own key or base LiteLLM's global chains at request time, so none of them stops startup, and a deployment with its own key and base starts as before
#[rstest]
#[case::aleph_alpha_prefix_without_api_key(
    "      model: aleph_alpha/luminous-base-control\n      custom_llm_provider: aleph_alpha\n      api_base: https://api.aleph-alpha.com/complete\n"
)]
#[case::aleph_alpha_provider_without_api_base(
    "      model: luminous-base-control\n      custom_llm_provider: aleph_alpha\n      api_key: k\n"
)]
#[case::litellm_proxy_prefix_without_api_base(
    "      model: litellm_proxy/gemini/gemini-1.5-pro\n      api_key: k\n"
)]
#[case::litellm_proxy_provider_without_api_key(
    "      model: proxy-model\n      custom_llm_provider: litellm_proxy\n      api_base: https://proxy.example\n"
)]
#[case::custom_prefix_without_api_base("      model: custom/my-model\n      api_key: k\n")]
#[case::aleph_alpha_with_its_own_chain(
    "      model: aleph_alpha/luminous-base-control\n      custom_llm_provider: aleph_alpha\n      api_key: k\n      api_base: https://api.aleph-alpha.com/complete\n"
)]
#[case::litellm_proxy_with_its_own_chain(
    "      model: litellm_proxy/gemini/gemini-1.5-pro\n      api_key: k\n      api_base: https://proxy.example\n"
)]
#[case::custom_with_its_own_chain(
    "      model: custom/my-model\n      api_key: k\n      api_base: https://custom.example/generate\n"
)]
fn a_legacy_deployment_without_its_own_credentials_starts(#[case] params: &str) {
    let yaml = format!("model_list:\n  - model_name: chain-model\n    litellm_params:\n{params}");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .expect("the deployment starts");
    assert_eq!(chat.deployments.len(), 1_usize);
}

#[tokio::test]
async fn a_mocked_network_answers_without_opening_a_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let yaml = format!(
        "litellm_settings:\n  network_mock: true\nmodel_list:\n  - model_name: g\n    litellm_params:\n      model: openai/up\n      api_key: k\n      api_base: http://127.0.0.1:{port}/v1\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let request = ChatRequest::parse(br#"{"messages":[]}"#).unwrap();
    let answered = chat
        .send(chat.deployments.first().unwrap(), &request)
        .await
        .unwrap();
    assert!(answered.response.id.starts_with("chatcmpl-mock-"));
    let connected = timeout(Duration::from_millis(200), listener.accept()).await;
    connected.unwrap_err();
}

#[test]
fn a_mock_timeout_flag_reaches_its_deployment_model_id() {
    let yaml = "model_list:\n  - model_name: timed\n    litellm_params:\n      model: openai/up\n      api_key: k\n      mock_timeout: true\n  - model_name: plain\n    litellm_params:\n      model: openai/up\n      api_key: k\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [timed, plain] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    assert_eq!(
        chat.mock.mock_timeouts,
        BTreeSet::from([timed.model_id.clone()])
    );
    assert!(!chat.mock.mock_timeouts.contains(&plain.model_id));
    // the chat route reaches the executor only through a mock response, so the timeout carries a placeholder
    assert_eq!(
        chat.mock.responses.get(&timed.model_id),
        Some(&MockResponse::Text(String::new()))
    );
    assert!(!chat.mock.responses.contains_key(&plain.model_id));
}

// LiteLLM hashes mock_timeout into the model id, so the flagged deployment never shares its sibling's id
#[test]
fn a_mock_timeout_flag_gets_its_own_model_id_in_its_model_group() {
    let yaml = "model_list:\n  - model_name: mock\n    litellm_params:\n      model: openai/up\n      api_key: k\n      mock_response: hi\n      mock_timeout: true\n  - model_name: mock\n    litellm_params:\n      model: openai/up\n      api_key: k\n      mock_response: hi\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [timed, plain] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    assert_ne!(timed.model_id, plain.model_id);
    assert_eq!(
        chat.mock.mock_timeouts,
        BTreeSet::from([timed.model_id.clone()])
    );
    assert_eq!(
        chat.mock.responses.get(&timed.model_id),
        Some(&MockResponse::Text(String::from("hi")))
    );
    assert_eq!(
        chat.mock.responses.get(&plain.model_id),
        Some(&MockResponse::Text(String::from("hi")))
    );
}

// a flag-only deployment gets an id of its own, so its identical sibling stays out of the timeout set
#[test]
fn a_mock_timeout_flag_without_a_mock_response_keeps_its_sibling_unflagged() {
    let yaml = "model_list:\n  - model_name: mock\n    litellm_params:\n      model: openai/up\n      api_key: k\n      mock_timeout: true\n  - model_name: mock\n    litellm_params:\n      model: openai/up\n      api_key: k\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [timed, plain] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    assert_ne!(timed.model_id, plain.model_id);
    assert_eq!(
        chat.mock.mock_timeouts,
        BTreeSet::from([timed.model_id.clone()])
    );
    assert_eq!(
        chat.mock.responses.get(&timed.model_id),
        Some(&MockResponse::Text(String::new()))
    );
    assert!(!chat.mock.responses.contains_key(&plain.model_id));
}

// the flag reaches MockSettings, but a text-endpoint model takes the route that never reads it (deviation)
#[test]
fn a_text_completion_deployment_takes_the_text_endpoint_around_the_mock_timeout() {
    let yaml = "model_list:\n  - model_name: instruct\n    litellm_params:\n      model: text-completion-openai/gpt-3.5-turbo-instruct\n      api_key: k\n      mock_timeout: true\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let deployment = chat.deployments.first().unwrap();
    assert!(chat.mock.mock_timeouts.contains(&deployment.model_id));
    assert_eq!(
        chat_endpoint(deployment),
        ChatEndpoint::Text { convert: true }
    );
}

// the flag names one deployment, so the unflagged sibling in its model group still answers its mock response
#[tokio::test]
async fn a_mock_timeout_flag_leaves_its_model_group_sibling_answering() {
    let yaml = "model_list:\n  - model_name: mock\n    litellm_params:\n      model: openai/up\n      api_base: http://127.0.0.1:1\n      api_key: k\n      mock_response: hi\n      mock_timeout: true\n      timeout: 0.01\n  - model_name: mock\n    litellm_params:\n      model: openai/up\n      api_base: http://127.0.0.1:1\n      api_key: k\n      mock_response: hi\n      timeout: 0.01\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [timed, plain] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    let request = ChatRequest::parse(br#"{"model":"mock","messages":[]}"#).unwrap();
    let error = chat
        .send(timed, &request)
        .await
        .err()
        .expect("the flagged deployment answers the timeout");
    assert!(matches!(error, ChatError::Timeout));
    let answered = chat
        .send(plain, &request)
        .await
        .expect("the unflagged sibling still answers its mock response");
    assert_eq!(
        answered.response.choices[0].message.content.as_deref(),
        Some("hi")
    );
}

#[test]
fn a_deployment_drop_policy_reaches_its_chat_deployment() {
    let yaml = "model_list:\n  - model_name: first\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: k\n  - model_name: second\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: k\n      drop_params: true\n      additional_drop_params:\n        - temperature\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let [first, second] = chat.deployments.as_slice() else {
        panic!("both deployments start");
    };
    assert_eq!(first.drop_policy, DeploymentDropPolicy::default());
    assert_eq!(second.drop_policy.drop_params, Some(true));
    assert_eq!(
        second.drop_policy.additional_drop_params,
        vec![String::from("temperature")]
    );
}

// The Messages stream the Anthropic adapter reads, rebuilt by the completion bridge as text-completion frames.
const BRIDGED_EVENTS: &str = r#"data: {"type":"message_start","message":{"id":"msg_stream","role":"assistant","model":"claude-3-haiku-20240307","usage":{"input_tokens":10,"output_tokens":1}}}

data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}

data: {"type":"content_block_stop","index":0}

data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}

data: {"type":"message_stop"}

"#;

// The gateway router over one model_list entry, with the environment its config and client read.
async fn chat_application(source: &str, environment: &BTreeMap<String, String>) -> Router {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    let chat = chat_executor(&config, environment, StdRng::seed_from_u64(3)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let (app, _state) = application(&config, chat, shared, &TaskTracker::new())
        .await
        .unwrap();
    app
}

// The local beta-header switch keeps the adapter on plain Messages headers, as LiteLLM's local mode does.
async fn bridged_completion_application(address: SocketAddr) -> Router {
    let environment = BTreeMap::from([(
        String::from("LITELLM_LOCAL_ANTHROPIC_BETA_HEADERS"),
        String::from("true"),
    )]);
    let source = format!(
        "model_list:\n  - {{model_name: chat-model, litellm_params: {{model: anthropic/claude-3-haiku-20240307, api_base: 'http://{address}', api_key: oracle-key, timeout: 30}}}}\n"
    );
    chat_application(&source, &environment).await
}

fn assert_bridged_response(response: &Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok());
    assert!(
        content_type.is_some_and(|value| value.starts_with("text/event-stream")),
        "{content_type:?}"
    );
}

fn assert_bridged_stream(raw: &str) {
    assert!(raw.contains(r#""object":"text_completion""#), "{raw}");
    assert!(raw.contains(r#""text":"hello""#), "{raw}");
    assert!(raw.ends_with("data: [DONE]\n\n"), "{raw:?}");
}

// The adapter dumps its Messages body with Python's json.dumps spacing, so the stream flag is read back as JSON.
#[derive(serde::Deserialize)]
struct SentStream {
    stream: Option<bool>,
}

fn assert_bridged_request(sent: &ProviderRequest) {
    assert!(sent.line.starts_with("POST /v1/messages"), "{}", sent.line);
    let parsed: SentStream = serde_json::from_str(&sent.body).expect("the sent Messages request");
    assert_eq!(parsed.stream, Some(true));
}

// Only the bridged path hands the adapter its runtime, so an Anthropic completion stream must take it and end with [DONE].
#[tokio::test]
async fn a_bridged_anthropic_stream_ends_after_its_bytes_on_the_completion_route() {
    let upstream = serve(
        reply(
            "200 X",
            &[("content-type", "application/json")],
            BRIDGED_EVENTS,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let app = bridged_completion_application(upstream.address).await;
    let request = Request::post("/v1/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer oracle-master")
        .header("x-litellm-call-id", "caller-id")
        .body(Body::from(
            r#"{"model":"chat-model","prompt":"Once upon a time","stream":true}"#,
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_bridged_response(&response);
    let raw = String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert_bridged_stream(&raw);
    assert_bridged_request(&upstream.finish().unwrap());
}

// The sent OpenAI body's reasoning_effort, which the fake chat endpoint reads back as JSON.
#[derive(serde::Deserialize)]
struct SentEffort {
    reasoning_effort: Option<String>,
}

// The gateway builds its chat app from one openai deployment whose base is the fake endpoint.
async fn params_chat_application(address: SocketAddr, params: &str) -> Router {
    let source = format!(
        "model_list:\n  - {{model_name: effort-model, litellm_params: {{model: openai/gpt-effort-upstream, api_base: 'http://{address}', api_key: oracle-key{params}}}}}\n"
    );
    chat_application(&source, &BTreeMap::new()).await
}

// The SSE frames the streaming chat route reads back from the fake upstream.
const CHAT_EVENTS: &str = r#"data: {"id":"chatcmpl-effort","object":"chat.completion.chunk","created":1700000003,"model":"u","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}

data: {"id":"chatcmpl-effort","object":"chat.completion.chunk","created":1700000003,"model":"u","choices":[{"index":0,"delta":{"content":"Hello!"},"finish_reason":null}]}

data: {"id":"chatcmpl-effort","object":"chat.completion.chunk","created":1700000003,"model":"u","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#;

// The gateway's answer status and the request the fake upstream received; the fixture waits for the gateway however long it takes.
async fn gateway_chat(
    params: &str,
    body: &str,
) -> (StatusCode, Result<ProviderRequest, FixtureError>) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], ANSWER),
        Duration::ZERO,
    )
    .unwrap();
    let app = params_chat_application(upstream.address, params).await;
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer oracle-master")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let status = app.oneshot(request).await.unwrap().status();
    (status, upstream.finish())
}

// LiteLLM merges the deployment's litellm_params into the call, so a request without an effort takes the deployment's.
#[rstest]
#[case::the_deployments_effort(None, "low")]
#[case::the_requests_effort(Some("high"), "high")]
#[tokio::test]
async fn a_deployments_reasoning_effort_reaches_the_upstream_chat_call(
    #[case] requested: Option<&str>,
    #[case] expected: &str,
) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], ANSWER),
        Duration::ZERO,
    )
    .unwrap();
    let app = params_chat_application(upstream.address, ", reasoning_effort: low").await;
    let body = requested.map_or_else(
        || String::from(r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}]}"#),
        |value| format!(r#"{{"model":"effort-model","messages":[{{"role":"user","content":"hi"}}],"reasoning_effort":"{value}"}}"#),
    );
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer oracle-master")
        .header("x-litellm-call-id", "caller-id")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent: SentEffort = serde_json::from_str(&upstream.finish().unwrap().body).unwrap();
    assert_eq!(sent.reasoning_effort.as_deref(), Some(expected));
}

// LiteLLM merges the deployment's carriers under the request's kwargs and keeps their non-effort keys.
#[rstest]
#[case::absent(", reasoning: {effort: low, summary: auto}, output_config: {effort: low, budget_tokens: 1024}", r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}]}"#, r#"{"model":"gpt-effort-upstream","messages":[{"role":"user","content":"hi"}],"reasoning":{"effort":"low","summary":"auto"},"output_config":{"effort":"low","budget_tokens":1024}}"#)]
#[case::request_effort(", reasoning: {effort: low, summary: auto}, output_config: {effort: low, budget_tokens: 1024}", r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#, r#"{"model":"gpt-effort-upstream","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high","reasoning":{"summary":"auto"},"output_config":{"budget_tokens":1024}}"#)]
#[case::extra_body(", extra_body: {reasoning: {effort: low, summary: auto}, vendor: order-1}", r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}]}"#, r#"{"model":"gpt-effort-upstream","messages":[{"role":"user","content":"hi"}],"reasoning":{"effort":"low","summary":"auto"},"vendor":"order-1"}"#)]
#[case::extra_body_request_effort(", extra_body: {reasoning: {effort: low, summary: auto}, vendor: order-1}", r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#, r#"{"model":"gpt-effort-upstream","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high","reasoning":{"summary":"auto"},"vendor":"order-1"}"#)]
#[tokio::test]
async fn a_deployments_reasoning_carriers_reach_the_upstream_chat_call(
    #[case] params: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let (status, sent) = gateway_chat(params, body).await;
    assert_eq!(status, StatusCode::OK);
    let upstream = ChatRequest::parse(sent.unwrap().body.as_bytes()).unwrap();
    assert_eq!(upstream, ChatRequest::parse(expected.as_bytes()).unwrap());
}

// The deployment's verbosity goes through the same supported-params check as a client's.
#[tokio::test]
async fn a_deployments_unsupported_param_is_refused_without_drop_params() {
    let (status, sent) = gateway_chat(
        ", verbosity: low",
        r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        matches!(sent, Err(FixtureError::NoRequest)),
        "the refused request never reaches the provider"
    );
}

// With drop_params the same deployment sends its other params and leaves the unsupported one out.
#[tokio::test]
async fn a_deployments_unsupported_param_is_dropped_with_drop_params() {
    let (status, sent) = gateway_chat(
        ", temperature: 0.2, verbosity: low, drop_params: true",
        r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let upstream = ChatRequest::parse(sent.unwrap().body.as_bytes()).unwrap();
    let expected = ChatRequest::parse(
        br#"{"model":"gpt-effort-upstream","messages":[{"role":"user","content":"hi"}],"temperature":0.2}"#,
    )
    .unwrap();
    assert_eq!(upstream, expected);
    assert!(
        !upstream.passthrough.contains_key("verbosity"),
        "{upstream:?}"
    );
}

// A streaming request takes the deployment's effort through the stream preparation too.
#[tokio::test]
async fn a_deployments_reasoning_effort_reaches_the_upstream_chat_stream() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            CHAT_EVENTS,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let app = params_chat_application(upstream.address, ", reasoning_effort: low").await;
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer oracle-master")
        .header("x-litellm-call-id", "caller-id")
        .body(Body::from(
            r#"{"model":"effort-model","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let sent: SentEffort = serde_json::from_str(&upstream.finish().unwrap().body).unwrap();
    assert_eq!(sent.reasoning_effort.as_deref(), Some("low"));
}

// the deployments resolve over the store the executor keeps, so an empty store leaves a bare model unplaced
#[test]
fn chat_executor_holds_the_store_it_is_given() {
    let yaml = "model_list:\n  - model_name: g\n    litellm_params:\n      model: gpt-4o\n      api_key: k\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let store = Arc::new(CatalogStore::bundled());
    let seeded = StdRng::seed_from_u64(1);
    let chat = chat_executor_over(&config, &BTreeMap::new(), seeded, Arc::clone(&store)).unwrap();
    assert!(Arc::ptr_eq(&chat.model_cost, &store));
    let swapped = Arc::new(CatalogSnapshot::default());
    store.store(Arc::clone(&swapped));
    assert!(Arc::ptr_eq(&chat.model_cost.load(), &swapped));
    let fresh = StdRng::seed_from_u64(1);
    let unplaced = chat_executor_over(&config, &BTreeMap::new(), fresh, Arc::default());
    assert!(matches!(
        unplaced,
        Err(ChatSetupError::Deployment {
            source: DeploymentError::Resolution { .. }
        })
    ));
}

mod xai_oauth;
