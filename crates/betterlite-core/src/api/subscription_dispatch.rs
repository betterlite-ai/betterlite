use std::fmt;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::thread::park_timeout;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::sections::chatgpt_headers::Settings as ChatGptHeaderSettings;
use betterlite_config::sections::chatgpt_token_store::Settings as ChatGptTokenSettings;
use betterlite_config::sections::copilot_chat::Settings as CopilotChatSettings;
use betterlite_config::sections::copilot_device::Settings as CopilotDeviceSettings;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chatgpt::login::http::ProxiedTransport;
use betterlite_openai::chatgpt::login::{ChatGptLogin, DeviceDisplay, Pause};
use betterlite_openai::chatgpt::token_store::files::LocalFiles as ChatGptFiles;
use betterlite_openai::chatgpt::token_store::{ChatGptTokenStore, Clock, StoreError};
use betterlite_openai::copilot::device_auth::Authenticator;
use betterlite_openai::copilot::device_auth::error::DeviceAuthError;
use betterlite_openai::copilot::device_auth::files::LocalFiles as CopilotFiles;
use betterlite_openai::copilot::device_auth::output::{
    OperatorOutput as _, StdoutOutput, StreamOutput,
};
use betterlite_openai::copilot::device_auth::sleeper::TokioSleeper;
use betterlite_openai::copilot::device_auth::transport::HttpTransport;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex;
use tokio::time::sleep;

pub mod model_info;
mod tests;

use self::model_info::{CopilotModelInfo, CopilotSource};
use crate::api::copilot_responses::model_gate::supports_responses_api;
use crate::xai_mistral::oauth::Account;

// LiteLLM's default HTTP client waits 600 seconds for an answer, as the ChatGPT transport does
const TOKEN_REQUEST_DEADLINE: Duration = Duration::from_mins(10);

pub type ChatGptLoginParts =
    ChatGptLogin<ChatGptFiles, SystemClock, ProxiedTransport, ChatGptDisplay<io::Stdout>>;
pub type CopilotAuthenticatorParts =
    Authenticator<CopilotFiles, TokioSleeper, HttpTransport, StdoutOutput>;

// Shared settings and client; a bad token directory fails the request, not startup.
pub struct SubscriptionRuntime {
    pub chatgpt_token_store: ChatGptTokenSettings,
    pub chatgpt_headers: ChatGptHeaderSettings,
    pub copilot_device: CopilotDeviceSettings,
    pub copilot_chat: CopilotChatSettings,
    // the Copilot Responses transforms walk nested input this deep, from LiteLLM's DEFAULT_MAX_RECURSE_DEPTH
    pub max_recurse_depth: i64,
    // EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER, read by main.py's Copilot stanza and its dispatch
    pub experimental_handler: bool,
    pub client: ProxiedClient,
    pub copilot_model_info: CopilotModelInfo,
    // the xAI identity and OAuth settings the config loaded, with the one lock every xAI token service refreshes under
    pub xai_account: Account,
}

impl fmt::Debug for SubscriptionRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubscriptionRuntime")
            .field("chatgpt_token_store", &self.chatgpt_token_store)
            .field("chatgpt_headers", &self.chatgpt_headers)
            .field("copilot_device", &self.copilot_device)
            .field("copilot_chat", &self.copilot_chat)
            .field("experimental_handler", &self.experimental_handler)
            .finish_non_exhaustive()
    }
}

impl SubscriptionRuntime {
    #[must_use]
    pub fn new(config: &Config, client: &ProxiedClient, model_cost: Arc<CatalogStore>) -> Self {
        Self {
            chatgpt_token_store: config.sections.chatgpt_token_store.clone(),
            chatgpt_headers: config.sections.chatgpt_headers.clone(),
            copilot_device: config.sections.copilot_device.clone(),
            copilot_chat: config.sections.copilot_chat.clone(),
            max_recurse_depth: config.sections.vertex_schema_shaping.max_recurse_depth,
            experimental_handler: config.sections.openai_provider.experimental_handler,
            client: client.clone(),
            copilot_model_info: CopilotModelInfo::new(config, model_cost),
            xai_account: Account {
                identity: config.sections.xai_identity.clone(),
                oauth: config.sections.xai_oauth_settings.clone(),
                refresh_lock: Arc::new(Mutex::new(())),
            },
        }
    }

    // LiteLLM builds its Authenticator on every call, and both constructors create the token directory
    pub fn chatgpt_login(&self) -> Result<ChatGptLoginParts, StoreError> {
        Ok(ChatGptLogin {
            store: ChatGptTokenStore::new(
                self.chatgpt_token_store.clone(),
                ChatGptFiles,
                SystemClock,
            )?,
            http: ProxiedTransport::new(self.client.clone()),
            display: ChatGptDisplay {
                output: StdoutOutput {
                    writer: io::stdout(),
                },
            },
        })
    }

    pub fn copilot_authenticator(&self) -> Result<CopilotAuthenticatorParts, DeviceAuthError> {
        Authenticator::new(
            self.copilot_device.clone(),
            CopilotFiles,
            TokioSleeper,
            HttpTransport {
                client: self.client.clone(),
                deadline: TOKEN_REQUEST_DEADLINE,
            },
            StdoutOutput {
                writer: io::stdout(),
            },
        )
    }

    // the catalog entry decides, with the deployment's own model_info laid over it; a failed lookup answers false
    pub async fn copilot_responses_supported(&self, model: &str) -> bool {
        let info = &self.copilot_model_info;
        let snapshot = info.model_cost.load();
        let mut source = CopilotSource {
            info,
            overlay: info.overlays.get(model),
            snapshot: &snapshot,
        };
        supports_responses_api(model, &mut source, &snapshot.catalog).await
    }
}

// Clock::sleep is reached only by the synchronous poll pause, which parks the calling thread.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Decimal {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(Decimal::ZERO, |elapsed| Decimal::from(elapsed.as_secs()))
    }

    fn sleep(&mut self, duration: Duration) {
        park_timeout(duration);
    }
}

impl Pause for SystemClock {
    fn pause(&mut self, duration: Duration) -> impl Future<Output = ()> + Send {
        sleep(duration)
    }
}

// LiteLLM prints these four lines once, through the same output writer the Copilot login uses
#[derive(Debug, Default)]
pub struct ChatGptDisplay<W> {
    pub output: StreamOutput<W>,
}

impl<W: io::Write> DeviceDisplay for ChatGptDisplay<W> {
    fn show(&mut self, verify_url: &str, user_code: &SecretString) {
        self.output.instructions(&format!(
            "Sign in with ChatGPT using device code:\n1) Visit {verify_url}\n2) Enter code: {}\nDevice codes are a common phishing target. Never share this code.",
            user_code.expose_secret()
        ));
    }
}
