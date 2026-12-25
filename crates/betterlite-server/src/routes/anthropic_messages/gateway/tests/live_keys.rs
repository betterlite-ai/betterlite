use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_http_fixture::request::Request;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::sync::Mutex as AsyncMutex;

use crate::messages_call::outcome::MessagesDispatch as _;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::{GatewayMessagesDispatch, MESSAGE, answering, clock, load, no_interceptors, object};

const CLAUDE: &str = "anthropic/claude-3-haiku-20240307";

type LiveMap = Arc<AsyncMutex<BTreeMap<String, String>>>;

// a gateway over a server whose live reader asks the recording manager for the hosted names and the live map for the rest
struct LiveGateway {
    state: ServerState,
    recording: Arc<RecordingReader>,
    map: LiveMap,
}

fn gateway(answers: &[(&str, &str)], hosted: &[&str]) -> LiveGateway {
    let recording = Arc::new(RecordingReader::default());
    recording.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    let map: LiveMap = Arc::default();
    let config = load("");
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let model_cost = Arc::clone(&executor.model_cost);
    let mut values = shared(model_cost, executor.client.clone(), BTreeMap::new()).unwrap();
    values.live_secrets = live_with_reader(
        Arc::clone(&recording),
        Some(hosted.iter().map(|name| (*name).to_owned()).collect()),
        Arc::clone(&map),
    );
    LiveGateway {
        state: ServerState::new(&config, Arc::new(executor), Arc::new(values)),
        recording,
        map,
    }
}

impl LiveGateway {
    // one /v1/messages call to a fresh upstream; api_key is the key the row names, if any
    async fn call(&self, model: &str, api_key: Option<&str>) -> Request {
        let upstream = answering(MESSAGE);
        let key = api_key.map_or_else(String::new, |named| format!(r#","api_key":"{named}""#));
        let data = object(&format!(
            r#"{{"model":"{model}","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"http://{}"{key}}}"#,
            upstream.address
        ));
        let dispatch = GatewayMessagesDispatch::new(&self.state, no_interceptors(), clock());
        dispatch.dispatch(data, None).await.unwrap();
        upstream.finish().unwrap()
    }

    fn reads(&self) -> Vec<String> {
        self.recording.reads.lock().unwrap().clone()
    }
}

fn header(request: &Request, name: &str) -> Option<String> {
    request.head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

#[tokio::test]
async fn live_keys_an_anthropic_row_sends_the_manager_key_and_its_next_answer() {
    let live = gateway(
        &[("ANTHROPIC_API_KEY", "vault-first")],
        &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
    );
    let first = live.call(CLAUDE, None).await;
    assert_eq!(header(&first, "x-api-key").as_deref(), Some("vault-first"));
    live.recording
        .answers
        .lock()
        .unwrap()
        .insert("ANTHROPIC_API_KEY".to_owned(), "vault-second".to_owned());
    let second = live.call(CLAUDE, None).await;
    assert_eq!(
        header(&second, "x-api-key").as_deref(),
        Some("vault-second")
    );
    assert_eq!(live.reads(), ["ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY"]);
}

#[tokio::test]
async fn live_keys_a_name_outside_the_hosted_keys_sends_the_live_map_value() {
    let live = gateway(
        &[("ANTHROPIC_API_KEY", "vault-key")],
        &["ANTHROPIC_AUTH_TOKEN"],
    );
    live.map
        .lock()
        .await
        .insert("ANTHROPIC_API_KEY".to_owned(), "map-key".to_owned());
    let sent = live.call(CLAUDE, None).await;
    assert_eq!(header(&sent, "x-api-key").as_deref(), Some("map-key"));
    assert!(live.reads().is_empty());
}

#[tokio::test]
async fn live_keys_a_row_naming_its_key_leaves_the_reader_unread() {
    let live = gateway(
        &[("ANTHROPIC_API_KEY", "vault-key")],
        &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_BASE",
        ],
    );
    let sent = live.call(CLAUDE, Some("row-key")).await;
    assert_eq!(header(&sent, "x-api-key").as_deref(), Some("row-key"));
    assert!(live.reads().is_empty());
}

#[tokio::test]
async fn live_keys_a_deepseek_row_sends_the_manager_key() {
    let live = gateway(
        &[("DEEPSEEK_API_KEY", "vault-deepseek")],
        &["DEEPSEEK_API_KEY"],
    );
    let sent = live.call("deepseek/deepseek-chat", None).await;
    assert_eq!(
        header(&sent, "x-api-key").as_deref(),
        Some("vault-deepseek")
    );
    assert_eq!(live.reads(), ["DEEPSEEK_API_KEY"]);
}

#[tokio::test]
async fn live_keys_a_tencent_row_with_no_key_anywhere_sends_the_anthropic_key() {
    let live = gateway(
        &[("ANTHROPIC_API_KEY", "vault-anthropic")],
        &["TENCENT_API_KEY", "ANTHROPIC_API_KEY"],
    );
    let sent = live.call("tencent/hunyuan-t1", None).await;
    assert_eq!(
        header(&sent, "x-api-key").as_deref(),
        Some("vault-anthropic")
    );
    assert_eq!(live.reads(), ["TENCENT_API_KEY", "ANTHROPIC_API_KEY"]);
}

#[tokio::test]
async fn live_keys_an_edenai_row_sends_the_manager_key_as_a_bearer() {
    let live = gateway(
        &[("EDENAI_API_KEY", "vault-eden")],
        &["EDENAI_API_KEY", "EDENAI_API_BASE"],
    );
    let sent = live.call("edenai/claude-3-haiku-20240307", None).await;
    assert_eq!(
        header(&sent, "authorization").as_deref(),
        Some("Bearer vault-eden")
    );
    assert_eq!(live.reads(), ["EDENAI_API_KEY", "EDENAI_API_BASE"]);
}
