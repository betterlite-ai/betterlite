use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::regional_host_keys::{Environment, Settings as RegionalKeys};
use betterlite_config::sections::user_url_policy::Settings as UserUrlPolicy;
use betterlite_http::gigachat_tokens::tokens::GigachatTokens;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::error::{SsrfError, UserUrlError};
use betterlite_openai::gigachat_chat::config::{GigachatBearer, GigachatImageUploader};
use betterlite_openai::gigachat_files::{GigachatFileUploader, GigachatFilesConfig};
use betterlite_openai::gigachat_utils::UuidIds;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex as AsyncMutex;

use crate::regional_host_dispatch::gigachat::{
    ChatUploads, GigachatTokenBearer, chat_config, completion_key, image_downloader,
};
use crate::self_hosted_dispatch::runtime::MediaSource as _;

use super::support::{FailingTokens, FakeTokens, FakeTransport, proxy_policy, secret};

const IMAGE: &str = "data:image/png;base64,iVBORw0KGgo=";

fn outbound_client() -> (ProxiedClient, UserUrlPolicy) {
    let policy = UserUrlPolicy::default();
    let client =
        ProxiedClient::outbound(&Arc::new(proxy_policy())).expect("the outbound client builds");
    (client, policy)
}

#[tokio::test]
async fn gigachat_token_bearer_returns_the_service_token() {
    let tokens = Arc::new(FakeTokens::new());
    let handle = Arc::clone(&tokens);
    let shared: Arc<dyn GigachatTokens> = handle;
    let bearer = GigachatTokenBearer { tokens: shared };
    let credentials = secret("client-id:client-secret");
    let token = bearer
        .access_token(Some(&credentials))
        .await
        .expect("the bearer answers");
    assert_eq!(token.expose_secret(), "token-1");
    assert_eq!(
        tokens
            .request()
            .credentials
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("client-id:client-secret"))
    );
}

#[tokio::test]
async fn gigachat_token_bearer_maps_a_missing_credentials_error() {
    let bearer = GigachatTokenBearer {
        tokens: Arc::new(FailingTokens),
    };
    let error = bearer
        .access_token(None)
        .await
        .expect_err("the failing service gives no token");
    assert_eq!(error.status_code, 401);
    assert_eq!(
        error.message,
        "GigaChat credentials are not set: fill in GIGACHAT_CREDENTIALS or GIGACHAT_API_KEY"
    );
    assert_eq!(error.headers, None);
}

#[tokio::test]
async fn the_uploader_reuses_its_cache_across_requests() {
    let (client, policy) = outbound_client();
    let transport = FakeTransport::new();
    let uploads = transport.counter();
    let bearer: Arc<dyn GigachatBearer> = Arc::new(GigachatTokenBearer {
        tokens: Arc::new(FakeTokens::new()),
    });
    let config = GigachatFilesConfig {
        bearer,
        ids: Arc::new(UuidIds),
        credentials: None,
        api_base: Some(String::from("https://gigachat.example/v1")),
        api_base_env: None,
        downloader: image_downloader(&client, &policy),
    };
    let uploader = GigachatFileUploader::new(transport, config, 8);
    let first = uploader.upload(IMAGE).await;
    let second = uploader.upload(IMAGE).await;
    assert_eq!(first, Some(String::from("file-1")));
    assert_eq!(second, first);
    assert_eq!(uploads.load(Ordering::SeqCst), 1_usize);
}

#[test]
fn the_image_downloader_takes_the_policy_validation_flag() {
    let (client, mut policy) = outbound_client();
    policy.user_url_validation = false;
    let downloader = image_downloader(&client, &policy);
    assert!(!downloader.urls.validation);
    assert!(Arc::ptr_eq(&downloader.client.policy, &client.policy));
}

#[test]
fn the_image_downloader_reads_a_policy_with_validation_on() {
    let (client, policy) = outbound_client();
    let downloader = image_downloader(&client, &policy);
    assert!(downloader.urls.validation);
}

#[rstest]
#[case::direct(false)]
#[case::shared(true)]
#[tokio::test]
async fn fixed_media_clients_keep_the_configured_policy(#[case] shared: bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings: {user_url_validation: false, user_url_allowed_hosts: ['127.0.0.1:443']}",
    )
    .unwrap();
    let (client, _) = outbound_client();
    let handle = Arc::new(client);
    let media = if shared {
        handle.media_client(&config)
    } else {
        handle.as_ref().media_client(&config)
    };
    assert_eq!(Arc::ptr_eq(&media.client, &handle), shared);
    assert!(Arc::ptr_eq(&media.client.policy, &handle.policy));
    assert!(!media.urls.validation);
    let validator = media.urls.validator;
    validator.validate_url("https://127.0.0.1/").await.unwrap();
    assert!(matches!(
        validator.validate_url("http://127.0.0.1/").await,
        Err(UserUrlError::Ssrf(SsrfError::BlockedAddress { .. }))
    ));
}

struct RecordingUploader;

impl ChatUploads for RecordingUploader {}

#[async_trait]
impl GigachatImageUploader for RecordingUploader {
    async fn upload(&self, _image_url: &str) -> Option<String> {
        Some(String::from("file-from-uploader"))
    }
}

// the chat path gets B8177's config with the token adapter and the uploader the caller keeps alive
#[tokio::test]
async fn chat_config_carries_the_bearer_and_the_uploader() {
    let bearer = GigachatTokenBearer {
        tokens: Arc::new(FakeTokens::new()),
    };
    let uploader = RecordingUploader;
    let config = chat_config(&bearer, &uploader);
    let token = config
        .bearer
        .access_token(None)
        .await
        .expect("the bearer answers");
    assert_eq!(token.expose_secret(), "token-1");
    assert_eq!(
        config.uploader.upload(IMAGE).await,
        Some(String::from("file-from-uploader"))
    );
}

// LiteLLM's five-step GigaChat chain, once get_llm_provider has put a GIGACHAT_API_KEY env into the passed key: request key, API key env, litellm.api_key, litellm.gigachat_key, credentials env
#[rstest]
#[case::request_key(
    [Some("sk-request"), Some("sk-env"), Some("sk-global"), Some("sk-section"), Some("sk-cred")],
    Some("sk-request")
)]
#[case::api_key_env_beats_the_globals(
    [None, Some("sk-env"), Some("sk-global"), Some("sk-section"), Some("sk-cred")],
    Some("sk-env")
)]
#[case::global_key(
    [None, None, Some("sk-global"), Some("sk-section"), Some("sk-cred")],
    Some("sk-global")
)]
#[case::section_key(
    [None, None, None, Some("sk-section"), Some("sk-cred")],
    Some("sk-section")
)]
#[case::credentials_env([None, None, None, None, Some("sk-cred")], Some("sk-cred"))]
#[case::no_key([None, None, None, None, None], None)]
#[tokio::test]
async fn gigachat_key_chain(#[case] sources: [Option<&str>; 5], #[case] expected: Option<&str>) {
    let [
        request_key,
        api_key_env,
        global_key,
        section_key,
        credentials_env,
    ] = sources;
    let environment: BTreeMap<String, String> = [
        ("GIGACHAT_API_KEY", api_key_env),
        ("GIGACHAT_CREDENTIALS", credentials_env),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
    .collect();
    let settings = RegionalKeys {
        api_base: None,
        api_key: global_key.map(secret),
        headers: None,
        gigachat_key: section_key.map(secret),
        nlp_cloud_key: None,
        environment: Environment::default(),
    };
    let passed = request_key.map(secret);
    let key = completion_key(
        &LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment)),
        },
        passed.as_ref(),
        &settings,
    )
    .await
    .expect("the environment answers");
    assert_eq!(
        key.as_ref().map(|secret| secret.expose_secret().to_owned()),
        expected.map(str::to_owned)
    );
}
