use super::{ChatDeployment, Config, Dispatch, Json, NativeError, ProxiedClient, SecretString};
use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create_http::config::{CreateParams, Headers};
use crate::api::subscription_dispatch::{SubscriptionRuntime, SystemClock};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::{Section as _, xai_identity, xai_oauth_settings};
use betterlite_openai::chatgpt::token_store::Clock as LoginClock;
use betterlite_openai::xai_tokens::transport::Transport;
use betterlite_openai::xai_tokens::{Clock, XaiOauth, error::XaiOauthError, files::LocalFiles};
use betterlite_openai::{xai_chat, xai_responses};
use rust_decimal::Decimal;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;

impl Clock for SystemClock {
    fn now(&self) -> Decimal {
        LoginClock::now(self)
    }
}

pub struct Tokens<T>(pub XaiOauth<LocalFiles, SystemClock, T>);

impl<T: Transport> xai_chat::OauthTokens for Tokens<T> {
    fn api_base(&self) -> String {
        self.0.settings.api_base.clone()
    }
    async fn access_token(&mut self) -> Result<SecretString, XaiOauthError> {
        self.0.get_access_token().await
    }
}
impl<T: Transport> xai_responses::OauthAccess for Tokens<T> {
    async fn access_token(&mut self) -> Result<SecretString, XaiOauthError> {
        self.0.get_access_token().await
    }
}

struct Environment<'env>(&'env dyn EnvironmentLookup);
impl EnvironmentLookup for Environment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0.lookup(name)
    }
    fn system_home(&self) -> Option<PathBuf> {
        self.0.system_home()
    }
}

pub struct Account {
    pub identity: xai_identity::Settings,
    pub oauth: xai_oauth_settings::Settings,
    // every token service this account hands out refreshes under the same lock
    pub refresh_lock: Arc<Mutex<()>>,
}
impl Account {
    // the caller's shared runtime owns the one lock every request's token service refreshes under
    pub fn from_env(
        env: &dyn EnvironmentLookup,
        runtime: &SubscriptionRuntime,
    ) -> Result<Self, ConfigFailure> {
        let lookup = Environment(env);
        let identity = xai_identity::Raw::default()
            .convert(&lookup)
            .map_err(ConfigFailure::new)?;
        let oauth = xai_oauth_settings::Raw::default()
            .convert(&lookup)
            .map_err(ConfigFailure::new)?;
        Ok(Self {
            identity,
            oauth,
            refresh_lock: Arc::clone(&runtime.refresh_lock),
        })
    }

    #[must_use]
    pub fn tokens<T>(&self, client: &T, timeout: Duration) -> Tokens<T>
    where
        T: Transport + Clone,
    {
        let service = XaiOauth::new(
            self.oauth.clone(),
            LocalFiles,
            SystemClock,
            client.clone(),
            timeout,
        )
        .with_refresh_lock(Arc::clone(&self.refresh_lock));
        Tokens(service)
    }

    #[must_use]
    pub fn responses_url(&self, params: &CreateParams) -> String {
        let input = xai_responses::UrlInput {
            api_base: params.api_base.as_deref(),
            litellm_api_base: None,
            api_key: params.api_key.as_ref(),
            settings: &self.identity,
            use_xai_oauth: params.extra.get("use_xai_oauth") == Some(&Json::Bool(true)),
            oauth_base: &self.oauth.api_base,
        };
        xai_responses::get_complete_url(&input)
    }

    pub async fn responses_headers<T>(
        &self,
        client: &T,
        model: &str,
        headers: Headers,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure>
    where
        T: Transport + Clone,
    {
        let mut tokens = self.tokens(client, Duration::from_secs(60));
        let input = xai_responses::Environment {
            headers,
            model,
            api_key: params.api_key.as_ref(),
            settings: &self.identity,
            use_xai_oauth: params.extra.get("use_xai_oauth") == Some(&Json::Bool(true)),
            oauth: &mut tokens,
        };
        xai_responses::validate_environment(input)
            .await
            .map_err(ConfigFailure::new)
    }
}

pub async fn xai_chat_target(
    dispatch: &Dispatch,
    id: &str,
    config: &Config,
    client: &ProxiedClient,
    refresh_lock: Arc<Mutex<()>>,
) -> Result<ChatDeployment, NativeError> {
    let mut target = dispatch.deployment(id)?.clone();
    if !target.litellm_model.starts_with("xai/") {
        return Err(NativeError::Unsupported);
    }
    let settings = &config.sections.xai_oauth_settings;
    let use_oauth = config
        .model_list
        .iter()
        .zip(&settings.deployments)
        .any(|(entry, enabled)| {
            *enabled
                && entry.model_name == target.model_group
                && entry.litellm_params.model.as_ref() == Some(&target.litellm_model)
                && entry.model_info.id.as_deref().is_none_or(|name| name == id)
        });
    let account = Account {
        identity: config.sections.xai_identity.clone(),
        oauth: settings.clone(),
        refresh_lock,
    };
    let base = Some(target.api_base.as_str()).filter(|value| !value.is_empty());
    let provider = xai_chat::provider_info(base, target.api_key.as_ref(), &account.identity);
    let (url, key) = if use_oauth && provider.api_key.is_none() {
        let tokens = account.tokens(client, target.timeout);
        let key = tokens.0.get_access_token().await?;
        (settings.api_base.clone(), Some(key))
    } else {
        (provider.api_base, provider.api_key)
    };
    target.override_base(&url)?;
    target.api_key = key;
    Ok(target)
}
