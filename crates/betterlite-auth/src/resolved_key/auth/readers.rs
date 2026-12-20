use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;

use super::UserAPIKeyAuth;

impl UserAPIKeyAuth {
    // LiteLLM_VerificationToken.aliases as JSON, since the pre-call step writes an alias target into the request body
    #[must_use]
    pub fn aliases(&self) -> BTreeMap<String, JsonValue> {
        let aliases = &self.view.token.aliases.0;
        aliases
            .iter()
            .map(|(name, target)| (name.clone(), json(target)))
            .collect()
    }

    // LiteLLM_VerificationToken.router_settings as JSON; None when the key row stores none
    #[must_use]
    pub fn router_settings(&self) -> Option<BTreeMap<String, JsonValue>> {
        let settings = self.view.token.router_settings.as_ref()?;
        Some(
            settings
                .0
                .iter()
                .map(|(name, setting)| (name.clone(), json(setting)))
                .collect(),
        )
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8802 names this public reader, since the key's fields stay pub(crate)
    pub fn team_id(&self) -> Option<&str> {
        self.view.token.team_id.as_deref()
    }
}

// JsonData is untagged JSON with string keys, so serializing it never fails
fn json(value: &JsonData) -> JsonValue {
    match serde_json::to_value(value) {
        Ok(converted) => converted,
        Err(error) => {
            tracing::warn!(%error, "a key column did not convert to JSON");
            JsonValue::Null
        }
    }
}
