use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io::{Cursor, Write as _};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{CallSettings, MessagesNativeRequest};
use betterlite_core::api::skills::hook::settings::{HookKwargs, HookSettings};
use betterlite_core::api::skills::wiring::lookup::SkillLookup;
use betterlite_core::api::skills::wiring::sandbox::{SkillsSandboxAdapter, sandbox_executor};
use betterlite_core::skills::sandbox::session::SessionError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_pyhost::host::PythonHost;
use betterlite_server_ops::hooks::litellm_skills::SkillsProxyHook;
use indexmap::IndexMap;
use secrecy::SecretString;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;
use tracing::field::{Field, Visit};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::super::advisor::build_ports;
use super::super::messages::MessagesDispatchAdapter;
use super::super::sandbox::{HostInitializer, SdkSessions};
use crate::state::ServerState;

pub(super) const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

pub(super) const STREAM: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-haiku-20240307\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

pub(super) fn load(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

pub(super) fn object(value: &str) -> JsonMap {
    serde_json::from_str(value).unwrap()
}

pub(super) fn principal() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

pub(super) fn caller(user_id: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn no_database_config() -> Config {
    let mut config = empty_config();
    config.sections.database_urls.config_url = Some(SecretString::from("not a database url"));
    config
}

pub(super) fn empty_config() -> Config {
    load("")
}

pub(super) fn anthropic_config(api_base: &str) -> Config {
    load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
}

pub(super) fn dispatch_input(api_base: &str, stream: bool) -> MessagesDispatchInput {
    let messages = vec![Json::Object(IndexMap::from([
        (String::from("role"), Json::Text(String::from("user"))),
        (String::from("content"), Json::Text(String::from("hello"))),
    ]))];
    MessagesDispatchInput {
        request: Some(MessagesNativeRequest {
            model: String::from("anthropic/claude-3-haiku-20240307"),
            messages,
            max_tokens: Some(16_i64),
            metadata: None,
            stop_sequences: None,
            stream,
            system: None,
            temperature: None,
            thinking: None,
            tool_choice: None,
            tools: None,
            top_k: None,
            top_p: None,
            container: None,
            api_base: Some(api_base.to_owned()),
            custom_llm_provider: None,
            presanitized: false,
            api_key: Some(SecretString::from("sk-upstream")),
            client: None,
        }),
        settings: CallSettings::default(),
        forwarded: IndexMap::new(),
    }
}

pub(super) fn archived(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(&mut output);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, data) in members {
        writer.start_file(*name, options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
    output.into_inner()
}

pub(super) fn manual_hook<Lookup>(
    state: &Arc<ServerState>,
    lookup: Lookup,
) -> SkillsProxyHook<Lookup, (), SkillsSandboxAdapter<SdkSessions>, MessagesDispatchAdapter>
where
    Lookup: SkillLookup + Sync,
{
    let settings = HookSettings::from(HookKwargs::default());
    let initializer: HostInitializer =
        Arc::new(|| -> Result<PythonHost, SessionError> { Err(SessionError::SdkMissing) });
    let sandbox = sandbox_executor(
        &settings,
        SdkSessions {
            deadline: Duration::from_secs(1),
            tasks: TaskTracker::new(),
            sessions: OnceCell::const_new(),
            initialization: Mutex::new(None),
            initializer,
        },
    );
    SkillsProxyHook::new(
        lookup,
        (),
        sandbox,
        MessagesDispatchAdapter {
            ports: build_ports(state),
        },
        settings,
    )
}

#[derive(Clone, Default)]
pub(super) struct CapturedLogs(Arc<Mutex<Vec<(Level, String)>>>);

impl CapturedLogs {
    pub(super) fn warnings(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(level, _)| *level == Level::WARN)
            .map(|(_, message)| message.clone())
            .collect()
    }
}

#[derive(Default)]
struct CapturedField(String);

impl Visit for CapturedField {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<Inner: Subscriber> Layer<Inner> for CapturedLogs {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        let mut field = CapturedField::default();
        event.record(&mut field);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((*event.metadata().level(), field.0));
    }
}

pub(super) fn capture() -> (CapturedLogs, DefaultGuard) {
    let logs = CapturedLogs::default();
    let guard = set_default(registry().with(logs.clone()));
    (logs, guard)
}
