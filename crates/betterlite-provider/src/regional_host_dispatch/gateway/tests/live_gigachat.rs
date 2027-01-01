use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::regional_host_keys::{Environment, Settings as RegionalKeys};
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::gigachat_chat::config::GigachatImageUploader as _;
use betterlite_openai::gigachat_utils::GIGACHAT_BASE_URL;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use crate::operation::{EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::{MAX_UPLOADERS, RegionalRuntime};
use crate::regional_host_dispatch::gigachat::{
    GigachatFilesSettings, GigachatTokenBearer, chat_config, completion_key, live_call,
};

use super::super::Regional;
use super::regional_calls::{CHAT, chat_request, loopback, regional_entry, reply, serve_once};
use super::{catalog, client, config};

const CHAT_REPLY: &str = r#"{"id":"chat-gigachat","created":1700000000,"model":"GigaChat-2","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;
const EMBEDDING_REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"emb","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

pub(crate) fn manager(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            answers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
        );
    reader
}

pub(crate) fn asked(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// the gateway runtime over a config, with the reader as its manager and the map as the process environment
pub(crate) fn live_runtime(
    config: &Config,
    reader: &Arc<RecordingReader>,
    hosted_keys: Option<Vec<String>>,
    environment: BTreeMap<String, String>,
) -> Arc<RegionalRuntime> {
    let secrets = live_with_reader(
        Arc::clone(reader),
        hosted_keys,
        Arc::new(AsyncMutex::new(environment)),
    );
    Arc::new(
        RegionalRuntime::new(
            config,
            &client(),
            Arc::new(ModelCatalog::default()),
            secrets,
        )
        .expect("the runtime"),
    )
}

// One GigaChat call prepared and executed against the loopback upstream, answering the request head it sent.
async fn sent_head(
    listener: TcpListener,
    request: &OperationRequest,
    entry: &Deployment,
    answer: &str,
) -> String {
    let provider = Provider::Regional(Regional::Gigachat);
    let prepared = provider
        .prepare(request, entry, &catalog())
        .expect("the prepared GigaChat call");
    let client = client();
    let raw_reply = reply(200, "application/json", answer);
    let (result, (head, _body)) = tokio::join!(
        provider.execute(&client, &prepared, entry),
        serve_once(listener, &raw_reply),
    );
    result.expect("the GigaChat call");
    head
}

// _complete_gigachat's chain asks the manager for each name only when every source before it is unset.
#[rstest]
#[case::passed_key(Some("sk-passed"), &[], None, Some("sk-passed"), &[])]
#[case::manager_api_key(None, &[("GIGACHAT_API_KEY", "sk-vault")], None, Some("sk-vault"), &["GIGACHAT_API_KEY"])]
#[case::settings_key(
    None,
    &[("GIGACHAT_CREDENTIALS", "sk-cred")],
    Some("sk-settings"),
    Some("sk-settings"),
    &["GIGACHAT_API_KEY"]
)]
#[case::manager_credentials(
    None,
    &[("GIGACHAT_CREDENTIALS", "sk-cred")],
    None,
    Some("sk-cred"),
    &["GIGACHAT_API_KEY", "GIGACHAT_CREDENTIALS"]
)]
#[case::all_unset(None, &[], None, None, &["GIGACHAT_API_KEY", "GIGACHAT_CREDENTIALS"])]
#[tokio::test]
async fn live_gigachat_completion_key_reads_in_order(
    #[case] passed: Option<&str>,
    #[case] answers: &[(&str, &str)],
    #[case] settings_key: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] names: &[&str],
) {
    let reader = manager(answers);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let settings = RegionalKeys {
        api_base: None,
        api_key: settings_key.map(SecretString::from),
        headers: None,
        gigachat_key: None,
        nlp_cloud_key: None,
        environment: Environment::default(),
    };
    let passed_key = passed.map(SecretString::from);

    let key = completion_key(&secrets, passed_key.as_ref(), &settings)
        .await
        .expect("the manager answers");

    assert_eq!(
        key.as_ref().map(|secret| secret.expose_secret().to_owned()),
        expected.map(str::to_owned)
    );
    assert_eq!(asked(&reader), names);
}

#[tokio::test]
async fn live_gigachat_chat_sends_the_manager_token_and_a_rotated_one_reaches_the_next_call() {
    let reader = manager(&[("GIGACHAT_ACCESS_TOKEN", "vault-token-one")]);
    let runtime = live_runtime(&config(), &reader, None, BTreeMap::new());
    let (first_listener, first_base) = loopback().await;
    let first_entry = regional_entry("GigaChat-2", &first_base, Arc::clone(&runtime));
    let first = sent_head(
        first_listener,
        &chat_request(CHAT, false),
        &first_entry,
        CHAT_REPLY,
    )
    .await;
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            String::from("GIGACHAT_ACCESS_TOKEN"),
            String::from("vault-token-two"),
        );
    let (second_listener, second_base) = loopback().await;
    let second_entry = regional_entry("GigaChat-2", &second_base, runtime);
    let second = sent_head(
        second_listener,
        &chat_request(CHAT, false),
        &second_entry,
        CHAT_REPLY,
    )
    .await;

    assert!(
        first.contains("authorization: Bearer vault-token-one"),
        "{first}"
    );
    assert!(
        second.contains("authorization: Bearer vault-token-two"),
        "{second}"
    );
}

#[tokio::test]
async fn live_gigachat_an_empty_api_base_sends_to_the_manager_base() {
    let (listener, base) = loopback().await;
    let vault_base = format!("{base}/vault/v1");
    let reader = manager(&[
        ("GIGACHAT_ACCESS_TOKEN", "vault-token"),
        ("GIGACHAT_API_BASE", vault_base.as_str()),
    ]);
    let entry = regional_entry(
        "GigaChat-2",
        "",
        live_runtime(&config(), &reader, None, BTreeMap::new()),
    );

    let head = sent_head(listener, &chat_request(CHAT, false), &entry, CHAT_REPLY).await;

    assert!(
        head.starts_with("POST /vault/v1/chat/completions "),
        "{head}"
    );
    assert!(head.contains("authorization: Bearer vault-token"), "{head}");
}

#[tokio::test]
async fn live_gigachat_an_embedding_reaches_the_manager_base_with_the_manager_token() {
    let (listener, base) = loopback().await;
    let vault_base = format!("{base}/vault/v1");
    let reader = manager(&[
        ("GIGACHAT_ACCESS_TOKEN", "vault-token"),
        ("GIGACHAT_API_BASE", vault_base.as_str()),
    ]);
    let entry = regional_entry(
        "EmbeddingsGigaR",
        "",
        live_runtime(&config(), &reader, None, BTreeMap::new()),
    );
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request: EmbeddingRequest::parse(br#"{"model":"emb","input":"hello"}"#)
            .expect("an embedding request"),
    }));

    let head = sent_head(listener, &request, &entry, EMBEDDING_REPLY).await;

    assert!(head.starts_with("POST /vault/v1/embeddings "), "{head}");
    assert!(head.contains("authorization: Bearer vault-token"), "{head}");
}

#[tokio::test]
async fn live_gigachat_a_base_outside_hosted_keys_is_read_from_the_map() {
    let (listener, base) = loopback().await;
    let reader = manager(&[("GIGACHAT_ACCESS_TOKEN", "vault-token")]);
    let environment =
        BTreeMap::from([(String::from("GIGACHAT_API_BASE"), format!("{base}/map/v1"))]);
    let hosted_keys = Some(vec![String::from("GIGACHAT_ACCESS_TOKEN")]);
    let entry = regional_entry(
        "GigaChat-2",
        "",
        live_runtime(&config(), &reader, hosted_keys, environment),
    );

    let head = sent_head(listener, &chat_request(CHAT, false), &entry, CHAT_REPLY).await;

    assert!(head.starts_with("POST /map/v1/chat/completions "), "{head}");
    assert_eq!(asked(&reader), ["GIGACHAT_ACCESS_TOKEN"]);
}

const IMAGE: &[u8] = br#"{"model":"g","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,YQ=="}}]}]}"#;
const OTHER_IMAGE: &[u8] = br#"{"model":"g","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,Yg=="}}]}]}"#;
const TOKEN: &str = "GIGACHAT_ACCESS_TOKEN";
const CREDENTIALS: &str = "GIGACHAT_CREDENTIALS";
const BASE: &str = "GIGACHAT_API_BASE";
const AUTH_URL: &str = "GIGACHAT_AUTH_URL";

struct RotatingReader {
    values: BTreeMap<&'static str, Vec<SecretString>>,
    counts: Mutex<BTreeMap<String, usize>>,
}

impl ManagerSecretReader for RotatingReader {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
            let count = counts.entry(secret_name.to_owned()).or_default();
            let index = *count;
            *count = count.checked_add(1)?;
            let values = self.values.get(secret_name)?;
            values.get(index).or_else(|| values.last()).cloned()
        })
    }
}

impl RotatingReader {
    fn reads(&self, name: &str) -> usize {
        self.counts
            .lock()
            .unwrap()
            .get(name)
            .copied()
            .unwrap_or_default()
    }
}

fn rotating_runtime(
    answers: &[(&'static str, &[&str])],
) -> (Arc<RegionalRuntime>, Arc<RotatingReader>) {
    let reader = Arc::new(RotatingReader {
        values: answers
            .iter()
            .map(|(name, values)| {
                (
                    *name,
                    values.iter().copied().map(SecretString::from).collect(),
                )
            })
            .collect(),
        counts: Mutex::default(),
    });
    let lookup = SecretLookup::environment_only();
    let shared = Arc::clone(&reader);
    *lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Vault(shared),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
    let secrets = LiveSecrets {
        lookup: Arc::new(lookup),
        environment: Arc::default(),
    };
    let runtime = RegionalRuntime::new(
        &config(),
        &client(),
        Arc::new(ModelCatalog::default()),
        secrets,
    )
    .unwrap();
    (Arc::new(runtime), reader)
}

fn upstream(bodies: &[&str]) -> (Serving<Vec<Request>>, String) {
    let server = serve_each(
        bodies
            .iter()
            .map(|body| reply(200, "application/json", body).into_bytes())
            .collect(),
    )
    .unwrap();
    let base = format!("http://{}", server.address);
    (server, base)
}

async fn send_image(entry: &Deployment, body: &'static [u8]) -> Result<(), OperationError> {
    let provider = Provider::Regional(Regional::Gigachat);
    let prepared = provider
        .prepare(&chat_request(body, false), entry, &catalog())
        .unwrap();
    let runtime = entry.regional.as_ref().unwrap();
    let sent = timeout(
        Duration::from_secs(5),
        provider.execute(&runtime.client, &prepared, entry),
    )
    .await
    .unwrap()?;
    provider.decode(&prepared, sent)?;
    Ok(())
}

#[derive(Deserialize)]
struct ChatBody {
    messages: [ImageMessage; 1],
}

#[derive(Deserialize)]
struct ImageMessage {
    attachments: Vec<String>,
}

fn check_post(request: &Request, path: &str, auth: &str) {
    assert_eq!(request.line, format!("POST {path} HTTP/1.1"));
    let headers: Vec<_> = request
        .head
        .lines()
        .filter_map(|line| line.strip_prefix("authorization: "))
        .collect();
    assert_eq!(headers, [auth]);
}

fn check_chat(request: &Request, auth: &str, id: &str) {
    check_post(request, "/chat/completions", auth);
    let body: ChatBody = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body.messages[0].attachments, [id]);
}

fn check_pair(pair: &[Request], auth: &str, id: &str) {
    assert_eq!(pair.len(), 2);
    check_post(&pair[0], "/files", auth);
    check_chat(&pair[1], auth, id);
}

const FILE_A: &str = r#"{"id":"file-a"}"#;
const FILE_B: &str = r#"{"id":"file-b"}"#;

#[rstest]
#[case::absent(&[])]
#[case::empty(&[""])]
#[tokio::test]
async fn default_endpoint_uses_a_live_attempt(#[case] values: &[&str]) {
    let (runtime, reader) = rotating_runtime(&[(BASE, values), (TOKEN, &["first", "second"])]);
    let live = live_call(&runtime.secrets, &runtime.keys, None, None)
        .await
        .unwrap();
    assert_eq!(live.base.as_deref(), Some(GIGACHAT_BASE_URL));
    let settings = GigachatFilesSettings {
        api_base: None,
        api_base_env: live.base.as_deref(),
        credentials: live.key.as_ref(),
    };
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let handle = runtime.uploader("default", &settings);
    let chat = chat_config(&bearer, &*handle);
    let first = chat.bearer.access_token(None).await.unwrap();
    let repeated = chat.bearer.access_token(None).await.unwrap();
    assert_eq!(first.expose_secret(), "first");
    assert_eq!(repeated.expose_secret(), "first");
    assert_eq!(reader.reads(BASE), 1);
    assert_eq!(reader.reads(TOKEN), 1);
    assert_eq!(format!("{runtime:?}"), "RegionalRuntime { .. }");
}

#[tokio::test]
async fn upload_one_bearer() {
    let (server, base) = upstream(&[FILE_A, CHAT_REPLY]);
    let (runtime, reader) = rotating_runtime(&[(TOKEN, &["first", "second"])]);
    let entry = regional_entry("GigaChat-2", &base, runtime);
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(TOKEN), 1);
    assert_eq!(reader.reads(BASE), 0);
    check_pair(&server.finish().unwrap(), "Bearer first", "file-a");
}

#[tokio::test]
async fn supplied_endpoint_needs_no_live_fallback() {
    let (runtime, reader) = rotating_runtime(&[(BASE, &["https://ignored.example"])]);
    let live = live_call(
        &runtime.secrets,
        &runtime.keys,
        None,
        Some("https://chosen.example"),
    )
    .await
    .unwrap();
    assert_eq!(live.base, None);
    assert_eq!(reader.reads(BASE), 0);
}

#[tokio::test]
async fn multiple_images_without_a_key() {
    let images = br#"{"model":"g","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,YQ=="}},{"type":"image_url","image_url":{"url":"data:image/png;base64,Yg=="}}]}]}"#;
    let (server, base) = upstream(&[FILE_A, FILE_B, CHAT_REPLY]);
    let (runtime, reader) = rotating_runtime(&[(TOKEN, &["first", "second"])]);
    let mut entry = regional_entry("GigaChat-2", &base, runtime);
    entry.api_key = None;
    send_image(&entry, images).await.unwrap();
    assert_eq!(reader.reads(TOKEN), 1);
    assert_eq!(reader.reads(CREDENTIALS), 1);
    assert_eq!(reader.reads("GIGACHAT_API_KEY"), 1);
    let sent = server.finish().unwrap();
    check_post(&sent[0], "/files", "Bearer first");
    check_post(&sent[1], "/files", "Bearer first");
    check_post(&sent[2], "/chat/completions", "Bearer first");
    let chat: ChatBody = serde_json::from_str(&sent[2].body).unwrap();
    assert_eq!(chat.messages[0].attachments, ["file-a", "file-b"]);
}

#[rstest]
#[case::explicit(false)]
#[case::environment(true)]
#[tokio::test]
async fn standalone_uploads_cannot_reuse_another_accounts_file(#[case] environment: bool) {
    let (server, base) = upstream(&[FILE_A, FILE_B, r#"{"id":"file-c"}"#]);
    let (runtime, reader) =
        rotating_runtime(&[(TOKEN, &["first", "second", "third"]), (BASE, &[&base])]);
    let supplied = (!environment).then_some(base.as_str());
    let live = live_call(&runtime.secrets, &runtime.keys, None, supplied)
        .await
        .unwrap();
    let settings = GigachatFilesSettings {
        api_base: supplied,
        api_base_env: live.base.as_deref(),
        credentials: live.key.as_ref(),
    };
    let uploader = runtime.uploader("same", &settings);
    let image = "data:image/png;base64,YQ==";
    let first = uploader.upload(image).await;
    let second = uploader.upload("data:image/png;base64,Yg==").await;
    let third = uploader.upload(image).await;
    assert_eq!(first.as_deref(), Some("file-a"));
    assert_eq!(second.as_deref(), Some("file-b"));
    assert_eq!(third.as_deref(), Some("file-c"));
    assert_eq!(reader.reads(TOKEN), 3);
    assert_eq!(reader.reads(BASE), usize::from(environment));
    assert!(runtime.uploaders.lock().unwrap().is_empty());
    let sent = server.finish().unwrap();
    check_post(&sent[0], "/files", "Bearer first");
    check_post(&sent[1], "/files", "Bearer second");
    check_post(&sent[2], "/files", "Bearer third");
}

#[rstest]
#[case::explicit(false)]
#[case::environment(true)]
#[tokio::test]
async fn overlapping_attempts_keep_their_own_bearers(#[case] environment: bool) {
    let (server, base) = upstream(&[FILE_B, FILE_A]);
    let (runtime, reader) = rotating_runtime(&[(TOKEN, &["first", "second"])]);
    let settings = GigachatFilesSettings {
        api_base: (!environment).then_some(base.as_str()),
        api_base_env: environment.then_some(base.as_str()),
        credentials: None,
    };
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let first = runtime.uploader("same", &settings);
    let second = runtime.uploader("same", &settings);
    let first_chat = chat_config(&bearer, &*first);
    let second_chat = chat_config(&bearer, &*second);
    let first_token = first_chat.bearer.access_token(None).await.unwrap();
    let second_token = second_chat.bearer.access_token(None).await.unwrap();
    assert_eq!(first_token.expose_secret(), "first");
    assert_eq!(second_token.expose_secret(), "second");
    let image = "data:image/png;base64,YQ==";
    let second_id = second_chat.uploader.upload(image).await;
    let first_id = first_chat.uploader.upload(image).await;
    assert_eq!(second_id.as_deref(), Some("file-b"));
    assert_eq!(first_id.as_deref(), Some("file-a"));
    assert_eq!(reader.reads(TOKEN), 2);
    let sent = server.finish().unwrap();
    check_post(&sent[0], "/files", "Bearer second");
    check_post(&sent[1], "/files", "Bearer first");
}

async fn rotate_credentials(second: &'static [u8]) -> Vec<Request> {
    let (oauth, url) = upstream(&[
        r#"{"access_token":"oauth-a"}"#,
        r#"{"access_token":"oauth-b"}"#,
    ]);
    let (server, base) = upstream(&[FILE_A, CHAT_REPLY, FILE_B, CHAT_REPLY]);
    let (runtime, reader) = rotating_runtime(&[
        (CREDENTIALS, &["account-a", "account-b"]),
        (AUTH_URL, &[&url]),
    ]);
    let mut entry = regional_entry("GigaChat-2", &base, runtime);
    entry.api_key = None;
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(CREDENTIALS), 1);
    assert_eq!(reader.reads(TOKEN), 1);
    send_image(&entry, second).await.unwrap();
    assert_eq!(reader.reads(CREDENTIALS), 2);
    assert_eq!(reader.reads(TOKEN), 2);
    let grants = oauth.finish().unwrap();
    check_post(&grants[0], "/", "Basic account-a");
    check_post(&grants[1], "/", "Basic account-b");
    server.finish().unwrap()
}

#[tokio::test]
async fn upload_new_image() {
    let sent = rotate_credentials(OTHER_IMAGE).await;
    check_pair(&sent[..2], "Bearer oauth-a", "file-a");
    check_pair(&sent[2..], "Bearer oauth-b", "file-b");
    assert!(sent[2].body.contains("\r\n\r\nb\r\n"));
}

#[tokio::test]
async fn upload_credentials_rotate() {
    let sent = rotate_credentials(IMAGE).await;
    check_pair(&sent[..2], "Bearer oauth-a", "file-a");
    check_pair(&sent[2..], "Bearer oauth-b", "file-b");
}

#[tokio::test]
async fn distinct_credentials_with_the_same_bearer() {
    let (server, base) = upstream(&[FILE_A, CHAT_REPLY, FILE_B, CHAT_REPLY]);
    let (runtime, reader) = rotating_runtime(&[
        (
            CREDENTIALS,
            &["shared-prefix-000-account-a", "shared-prefix-000-account-b"],
        ),
        (TOKEN, &["fixed"]),
    ]);
    let mut entry = regional_entry("GigaChat-2", &base, runtime);
    entry.api_key = None;
    send_image(&entry, IMAGE).await.unwrap();
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(CREDENTIALS), 2);
    assert_eq!(reader.reads(TOKEN), 2);
    let sent = server.finish().unwrap();
    check_pair(&sent[..2], "Bearer fixed", "file-a");
    check_pair(&sent[2..], "Bearer fixed", "file-b");
}

#[tokio::test]
async fn upload_token_rotates() {
    let (server, base) = upstream(&[FILE_A, CHAT_REPLY, FILE_B, CHAT_REPLY]);
    let (runtime, reader) = rotating_runtime(&[(TOKEN, &["direct-a", "direct-b"])]);
    let entry = regional_entry("GigaChat-2", &base, runtime);
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(TOKEN), 1);
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(TOKEN), 2);
    let sent = server.finish().unwrap();
    check_pair(&sent[..2], "Bearer direct-a", "file-a");
    check_pair(&sent[2..], "Bearer direct-b", "file-b");
}

#[tokio::test]
async fn upload_endpoint_changes() {
    let (first, first_base) = upstream(&[FILE_A, CHAT_REPLY]);
    let (second, second_base) = upstream(&[FILE_B, CHAT_REPLY]);
    let (runtime, reader) =
        rotating_runtime(&[(TOKEN, &["fixed"]), (BASE, &[&first_base, &second_base])]);
    let entry = regional_entry("GigaChat-2", "", runtime);
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(BASE), 1);
    check_pair(&first.finish().unwrap(), "Bearer fixed", "file-a");
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(BASE), 2);
    assert_eq!(reader.reads(TOKEN), 2);
    check_pair(&second.finish().unwrap(), "Bearer fixed", "file-b");
}

#[tokio::test]
async fn upload_cache_hit() {
    let (server, base) = upstream(&[FILE_A, CHAT_REPLY, CHAT_REPLY]);
    let (runtime, reader) = rotating_runtime(&[(TOKEN, &["fixed"])]);
    let entry = regional_entry("GigaChat-2", &base, runtime);
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(TOKEN), 1);
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(reader.reads(TOKEN), 2);
    let sent = server.finish().unwrap();
    check_pair(&sent[..2], "Bearer fixed", "file-a");
    check_chat(&sent[2], "Bearer fixed", "file-a");
}

#[derive(Clone, Copy)]
enum Access {
    Granted,
    MissingCredentials,
}

async fn exercise_uploaders(entry: &mut Deployment, access: Access) {
    for index in 0..=MAX_UPLOADERS {
        entry.model_id = Some(format!("group-{index}"));
        let result = send_image(entry, IMAGE).await;
        let expected = match access {
            Access::Granted => {
                result.unwrap();
                index.checked_add(1).unwrap().min(MAX_UPLOADERS)
            }
            Access::MissingCredentials => {
                check_missing_credentials(&result.unwrap_err());
                0
            }
        };
        let runtime = entry.regional.as_ref().unwrap();
        assert_eq!(runtime.uploaders.lock().unwrap().len(), expected);
    }
}

fn check_deployments(sent: &[Request], limit: usize) {
    let (initial, repeated) = sent.split_at(limit.checked_mul(2).unwrap());
    for pair in initial.as_chunks::<2>().0 {
        check_pair(pair, "Bearer fixed", "file-a");
    }
    check_chat(&repeated[0], "Bearer fixed", "file-a");
    check_pair(&repeated[1..], "Bearer fixed", "file-b");
}

#[rstest]
#[case::bare("GigaChat-2")]
#[case::prefixed("gigachat/GigaChat-2")]
#[tokio::test]
async fn upload_map_bound(#[case] model: &str) {
    let limit = MAX_UPLOADERS.checked_add(1).unwrap();
    let mut replies = [FILE_A, CHAT_REPLY].repeat(limit);
    replies.extend([CHAT_REPLY, FILE_B, CHAT_REPLY]);
    let (server, base) = upstream(&replies);
    let (runtime, reader) = rotating_runtime(&[(TOKEN, &["fixed"])]);
    let mut entry = regional_entry(model, &base, Arc::clone(&runtime));
    exercise_uploaders(&mut entry, Access::Granted).await;
    // The newest deployment is a hit, but the first has been evicted.
    send_image(&entry, IMAGE).await.unwrap();
    entry.model_id = Some("group-0".to_owned());
    send_image(&entry, IMAGE).await.unwrap();
    assert_eq!(runtime.uploaders.lock().unwrap().len(), MAX_UPLOADERS);
    assert_eq!(reader.reads(TOKEN), limit.checked_add(2).unwrap());
    check_deployments(&server.finish().unwrap(), limit);
}

fn check_missing_credentials(error: &OperationError) {
    let OperationError::Provider { response } = error else {
        panic!("expected an authentication error");
    };
    assert_eq!(response.status, 401);
    assert!(response.headers.is_empty());
    assert_eq!(
        response.body,
        b"GigaChat credentials are not set: fill in GIGACHAT_CREDENTIALS or GIGACHAT_API_KEY"
    );
}

#[rstest]
#[case::bare("GigaChat-2")]
#[case::prefixed("gigachat/GigaChat-2")]
#[tokio::test]
async fn upload_map_bound_auth_failure(#[case] model: &str) {
    let server = serve(
        reply(200, "application/json", CHAT_REPLY).into_bytes(),
        Duration::ZERO,
    )
    .unwrap();
    let (runtime, reader) = rotating_runtime(&[]);
    let mut entry = regional_entry(model, &format!("http://{}", server.address), runtime);
    entry.api_key = None;
    exercise_uploaders(&mut entry, Access::MissingCredentials).await;
    assert_eq!(
        reader.reads(CREDENTIALS),
        MAX_UPLOADERS.checked_add(1).unwrap()
    );
    assert_eq!(reader.reads(TOKEN), MAX_UPLOADERS.checked_add(1).unwrap());
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn rejected_oauth_cannot_populate_the_cache() {
    let oauth = serve(
        reply(403, "text/plain", "private-credential").into_bytes(),
        Duration::ZERO,
    )
    .unwrap();
    let server = serve(
        reply(200, "application/json", CHAT_REPLY).into_bytes(),
        Duration::ZERO,
    )
    .unwrap();
    let url = format!("http://{}/oauth", oauth.address);
    let (runtime, reader) =
        rotating_runtime(&[(CREDENTIALS, &["private-credential"]), (AUTH_URL, &[&url])]);
    let mut entry = regional_entry(
        "GigaChat-2",
        &format!("http://{}", server.address),
        Arc::clone(&runtime),
    );
    entry.api_key = None;
    let error = send_image(&entry, IMAGE).await.unwrap_err();
    assert!(!format!("{error} {error:?}").contains("private-credential"));
    let OperationError::Provider { response } = error else {
        panic!("expected an OAuth failure");
    };
    assert_eq!(response.status, 403);
    assert!(response.headers.is_empty());
    check_post(
        &oauth.finish().unwrap(),
        "/oauth",
        "Basic private-credential",
    );
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(reader.reads(CREDENTIALS), 1);
    assert!(runtime.uploaders.lock().unwrap().is_empty());
}
