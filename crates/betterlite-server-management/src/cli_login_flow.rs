pub mod cache;
pub mod error;
mod start;
mod tests;

use self::cache::{Local, Shared, Store, Stores};
use crate::cli_login_pages::SUCCESS_PAGE;
use crate::sso_login_entry::state::{SharedEntropy, SsoLoginEntryState};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequest as _, RawPathParams, Request, State};
use axum::response::{Html, IntoResponse as _, Response};
use axum::routing::post;
use betterlite_config::cli_login_flow::Settings;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_config::types::Config;
use betterlite_models::decisions::Extra;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_server_base::custom_url::CustomUrls;
use form_urlencoded::parse;
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use std::str;
use std::sync::Arc;
use subtle::ConstantTimeEq as _;

use self::error::LoginError as Error;
const ALPHABET: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const SOURCE: &str = "litellm-cli";
pub const TTL: u32 = 600;

#[derive(Clone)]
pub struct Login {
    pub stores: Stores,
    pub settings: Settings,
    pub urls: CustomUrls,
    pub entropy: SharedEntropy,
}

impl Login {
    pub(crate) fn load(
        entry: &SsoLoginEntryState,
        config: &Config,
        general: &SettingsStore,
        local: Option<&Arc<Local>>,
    ) -> Result<Self, ConfigError> {
        let redis = entry
            .verifiers
            .redis
            .as_ref()
            .map(|cache| -> Arc<dyn Store> { Arc::new(Shared(Arc::clone(cache))) });
        Ok(Self {
            settings: Settings::load(config, general)?,
            stores: Stores {
                local: local.map(|memory| -> Arc<dyn Store> { Arc::<Local>::clone(memory) }),
                redis,
            },
            urls: entry.custom_urls.clone(),
            entropy: entry.entropy.clone(),
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Flow {
    pub poll_secret_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_code_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_complete_token_hash: Option<String>,
    #[serde(default)]
    pub sso_complete: bool,
    #[serde(default)]
    pub user_code_verified: bool,
    // Preserve the callback's full grant record for the poller, including provider-specific metadata.
    pub session_data: Option<Extra>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Flow {
    #[must_use]
    pub fn verify_poll_secret(&self, supplied: Option<&SecretString>) -> bool {
        supplied.is_some_and(|secret| {
            let hash = hash_token(secret.expose_secret());
            bool::from(hash.as_bytes().ct_eq(self.poll_secret_hash.as_bytes()))
        })
    }

    fn verify(&mut self, form: &CompleteForm) -> Result<(), Error> {
        let code = self.user_code_hash.as_deref().unwrap_or_default();
        let browser = self
            .browser_complete_token_hash
            .as_deref()
            .unwrap_or_default();
        let valid_code = code.as_bytes().ct_eq(form.code_hash.as_bytes());
        let valid_browser = browser.as_bytes().ct_eq(form.browser_hash.as_bytes());
        if !bool::from(valid_code & valid_browser) {
            return Err(Error::InvalidCode);
        }
        self.user_code_verified = true;
        Ok(())
    }
}

pub fn decode_cli_flow(bytes: &[u8]) -> Result<Flow, Error> {
    // Redis can return JSON text as a JSON string or as the decoded document.
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'"') {
        let json: String = serde_json::from_slice(bytes)?;
        return Ok(serde_json::from_str(&json)?);
    }
    Ok(serde_json::from_slice(bytes)?)
}

pub struct CompleteForm {
    code_hash: String,
    browser_hash: String,
}

fn code_hash(value: &str) -> String {
    let categories = CodePointMapData::<GeneralCategory>::new();
    let normalized: String = value
        .chars()
        .flat_map(char::to_uppercase)
        .filter(|letter| {
            let category = categories.get(*letter);
            GeneralCategoryGroup::Letter.contains(category)
                || GeneralCategoryGroup::Number.contains(category)
        })
        .collect();
    hash_token(&normalized)
}

pub fn decode_cli_complete_form(bytes: &[u8]) -> Result<CompleteForm, Error> {
    let body = str::from_utf8(bytes)?;
    let mut code = None;
    let mut browser: Option<SecretString> = None;
    for (name, value) in parse(body.as_bytes()).filter(|(_, value)| !value.is_empty()) {
        match name.as_ref() {
            "user_code" if code.is_none() => code = Some(code_hash(&value)),
            "browser_complete_token" if browser.is_none() => {
                browser = Some(SecretString::from(value.into_owned()));
            }
            _ => {}
        }
    }
    Ok(CompleteForm {
        code_hash: code.unwrap_or_else(|| hash_token("")),
        browser_hash: browser.as_ref().map_or_else(
            || hash_token(""),
            |secret| hash_token(secret.expose_secret()),
        ),
    })
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("cli-").is_some_and(|tail| {
        (12..=124).contains(&tail.len())
            && tail
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

fn displayed(code: &str) -> bool {
    let Some((first, last)) = code.split_once('-') else {
        return false;
    };
    first.len() == 4
        && last.len() == 4
        && first
            .chars()
            .chain(last.chars())
            .all(|letter| ALPHABET.contains(letter))
}

#[must_use]
pub fn cli_state(source: Option<&str>, key: Option<&str>, code: Option<&str>) -> Option<String> {
    if source != Some(SOURCE) {
        return None;
    }
    let id = key.filter(|value| !value.is_empty())?;
    let prefix = format!("litellm-session-token:{id}");
    Some(match code.filter(|value| displayed(value)) {
        Some(prefill) => format!("{prefix}:{prefill}"),
        None => prefix,
    })
}

pub fn routes(login: Login) -> Router {
    Router::new()
        .route("/sso/cli/start", post(start::start))
        .route("/sso/cli/complete/{login_id}", post(complete))
        .with_state(login)
}

async fn complete(
    State(login): State<Login>,
    params: RawPathParams,
    request: Request,
) -> Result<Response, Error> {
    // The public router dispatches through a second router, so axum keeps one login_id capture per match.
    let id = params
        .iter()
        .find_map(|(name, value)| (name == "login_id").then_some(value))
        .ok_or(Error::InvalidId)?;
    let mut flow = login.stores.load(id).await?;
    if !flow.sso_complete || flow.session_data.as_ref().is_none_or(Extra::is_empty) {
        return Err(Error::NotReady);
    }
    let bytes = match Bytes::from_request(request, &()).await {
        Ok(body) => body,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    flow.verify(&decode_cli_complete_form(&bytes)?)?;
    login.stores.save(id, &flow).await?;
    Ok(Html(SUCCESS_PAGE).into_response())
}
