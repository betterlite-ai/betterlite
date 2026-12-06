use std::fmt;
use std::future::Future;
use std::io;
use std::thread::park_timeout;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::sections::chatgpt_headers::Settings as ChatGptHeaderSettings;
use betterlite_config::sections::chatgpt_token_store::Settings as ChatGptTokenSettings;
use betterlite_config::sections::copilot_chat::Settings as CopilotChatSettings;
use betterlite_config::sections::copilot_device::Settings as CopilotDeviceSettings;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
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
use tokio::time::sleep;

mod tests;

// LiteLLM's default HTTP client waits 600 seconds for an answer, as the ChatGPT transport does
const TOKEN_REQUEST_DEADLINE: Duration = Duration::from_mins(10);

pub type ChatGptLoginParts =
    ChatGptLogin<ChatGptFiles, SystemClock, ProxiedTransport, ChatGptDisplay<io::Stdout>>;
pub type CopilotAuthenticatorParts =
    Authenticator<CopilotFiles, TokioSleeper, HttpTransport, StdoutOutput>;

// One server's subscription settings and client, shared by every chatgpt and github_copilot deployment.
// Neither constructor below runs here, so a token directory that cannot be created fails the request, not startup.
pub struct SubscriptionRuntime {
    pub chatgpt_token_store: ChatGptTokenSettings,
    pub chatgpt_headers: ChatGptHeaderSettings,
    pub copilot_device: CopilotDeviceSettings,
    pub copilot_chat: CopilotChatSettings,
    // EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER, read by main.py's Copilot stanza and its dispatch
    pub experimental_handler: bool,
    client: ProxiedClient,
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
    pub fn new(config: &Config, client: &ProxiedClient) -> Self {
        Self {
            chatgpt_token_store: config.sections.chatgpt_token_store.clone(),
            chatgpt_headers: config.sections.chatgpt_headers.clone(),
            copilot_device: config.sections.copilot_device.clone(),
            copilot_chat: config.sections.copilot_chat.clone(),
            experimental_handler: config.sections.openai_provider.experimental_handler,
            client: client.clone(),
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
}

// The token store compares expiry with Decimal epoch seconds; the async login wait uses Pause, so only
// wait_for_access_token's synchronous poll pause parks a thread.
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
