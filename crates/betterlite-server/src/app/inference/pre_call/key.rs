use std::borrow::Borrow;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::{aliases, router_settings, team_id};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::pre_call::key::PreCallKey;

// PreCallKey and UserAPIKeyAuth live in two other crates, so the step runs over this holder of one request's key
pub(super) struct StepKey {
    pub(super) auth: UserAPIKeyAuth,
    aliases: JsonMap,
    router_settings: Option<JsonValue>,
}

impl From<&UserAPIKeyAuth> for StepKey {
    fn from(auth: &UserAPIKeyAuth) -> Self {
        Self {
            aliases: aliases(auth).into_iter().collect(),
            router_settings: router_settings(auth)
                .map(|settings| JsonValue::Object(settings.into_iter().collect())),
            auth: auth.clone(),
        }
    }
}

impl PreCallKey for StepKey {
    fn team_id(&self) -> Option<&str> {
        team_id(&self.auth)
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        Some(&self.aliases)
    }

    fn key_router_settings(&self) -> Option<&JsonValue> {
        self.router_settings.as_ref()
    }
}

impl Borrow<UserAPIKeyAuth> for StepKey {
    fn borrow(&self) -> &UserAPIKeyAuth {
        &self.auth
    }
}
