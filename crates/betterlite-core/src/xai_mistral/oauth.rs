use super::{Json, SecretString};
use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create_http::config::{CreateParams, Headers};
use crate::api::subscription_dispatch::SystemClock;
use betterlite_config::sections::{xai_identity, xai_oauth_settings};
use betterlite_openai::chatgpt::token_store::Clock as LoginClock;
use betterlite_openai::xai_tokens::transport::Transport;
use betterlite_openai::xai_tokens::{Clock, XaiOauth, error::XaiOauthError, files::LocalFiles};
use betterlite_openai::{xai_chat, xai_responses};
use rust_decimal::Decimal;
use std::{sync::Arc, time::Duration};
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

pub struct Account {
    pub identity: xai_identity::Settings,
    pub oauth: xai_oauth_settings::Settings,
    // every token service this account hands out refreshes under the same lock
    pub refresh_lock: Arc<Mutex<()>>,
}
impl Account {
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
