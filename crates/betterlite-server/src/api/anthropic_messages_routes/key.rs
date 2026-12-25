use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::custom_headers::input::{CustomHeadersError, KeyHeaderView};
use crate::pre_call::key::PreCallKey;

const PROXY_ADMIN: &str = "proxy_admin";

// LiteLLM reads the user's key in the handler, the pre-call step and the headers; this is the one view of it
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("the key's fields cannot be read")]
    Fields(#[source] serde_json::Error),
    #[error(transparent)]
    Headers(#[from] CustomHeadersError),
}

#[derive(Clone)]
pub struct MessagesKey {
    team_id: Option<String>,
    aliases: Option<JsonMap>,
    router_settings: Option<JsonValue>,
    pub(crate) is_proxy_admin: bool,
    // user_api_key_dict.request_route, the route post_call_failure_hook reads to tell proxy-only errors apart
    pub(crate) request_route: Option<String>,
    pub(crate) headers: KeyHeaderView,
    // the production pre-call step and ProxyLogging take the whole key, as LiteLLM passes user_api_key_dict on
    pub(crate) auth: UserAPIKeyAuth,
}

impl MessagesKey {
    pub fn new(auth: &UserAPIKeyAuth) -> Result<Self, KeyError> {
        let encoded = serde_json::to_value(auth).map_err(KeyError::Fields)?;
        let team_id = encoded
            .get("team_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let aliases = encoded
            .get("aliases")
            .and_then(JsonValue::as_object)
            .cloned();
        let router_settings = encoded.get("router_settings").cloned();
        let request_route = encoded
            .get("request_route")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let is_proxy_admin =
            encoded.get("user_role").and_then(JsonValue::as_str) == Some(PROXY_ADMIN);
        let headers = KeyHeaderView::from_key(auth)?;
        Ok(Self {
            team_id,
            aliases,
            router_settings,
            is_proxy_admin,
            request_route,
            headers,
            auth: auth.clone(),
        })
    }
}

impl PreCallKey for MessagesKey {
    fn team_id(&self) -> Option<&str> {
        self.team_id.as_deref()
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        self.aliases.as_ref()
    }

    fn key_router_settings(&self) -> Option<&JsonValue> {
        self.router_settings.as_ref()
    }
}
