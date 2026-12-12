use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::fallback_attempts::targets::has_client_fallback_format;
use betterlite_router::router_predicates::JsonMap;
use indexmap::IndexMap;

use super::{Failure, ProviderFailure};

pub(super) struct Controls {
    pub(super) request: JsonMap,
    pub(super) overrides: Option<Vec<FallbackChainEntry>>,
}

impl Controls {
    #[rustfmt::skip]
    pub(super) fn read(data: &Object, key: &UserAPIKeyAuth) -> Result<Self, Failure> {
        // Only the engine gets the authenticated token. The SDK sees the original caller metadata.
        let token = serde_json::to_value(key).map_err(|error| Failure::Provider(ProviderFailure::status(500, error.to_string())))?;
        let disabled = token.get("metadata").and_then(|fields| fields.get("disable_fallbacks"))
            .and_then(JsonValue::as_bool).or_else(|| data.get("disable_fallbacks").and_then(JsonValue::as_bool));
        let auth = serde_json::from_value(token).map_err(|error| Failure::Provider(ProviderFailure::status(500, error.to_string())))?;
        let metadata = JsonMap::from([("user_api_key_auth".to_owned(), auth)]);
        let mut request = JsonMap::from([("metadata".to_owned(), Json::Object(metadata))]);
        if let Some(flag) = disabled {
            request.insert("disable_fallbacks".to_owned(), Json::Bool(flag));
        }
        for name in ["model", "max_fallbacks", "num_retries"] {
            if let Some(value) = data.get(name) {
                let field = serde_json::from_value(value.clone()).map_err(|error| Failure::Invalid(error.to_string()))?;
                request.insert(name.to_owned(), field);
            }
        }
        let overrides = data.get("fallbacks").filter(|value| !value.is_null()).map(parse).transpose()?;
        Ok(Self { request, overrides })
    }
}

#[rustfmt::skip]
fn parse(value: &JsonValue) -> Result<Vec<FallbackChainEntry>, Failure> {
    let invalid = |_error| Failure::Invalid("fallbacks must contain model names or parameter objects".to_owned());
    let items = serde_json::from_value::<Vec<Json>>(value.clone()).map_err(invalid)?;
    let entries: Vec<FallbackChainEntry> = if has_client_fallback_format(Some(&items)) {
        let targets = serde_json::from_value::<Vec<FallbackTarget>>(value.clone()).map_err(invalid)?;
        vec![FallbackChainEntry::Group(IndexMap::from([("*".to_owned(), targets)]))]
    } else {
        serde_json::from_value(value.clone()).map_err(invalid)?
    };
    // Never let request targets replace the server's destination, credentials or store.
    let allowed = ["timeout", "request_timeout", "max_num_results", "ranking_options", "rewrite_query", "filters"];
    for entry in &entries {
        let FallbackChainEntry::Group(groups) = entry else { return Err(Failure::Invalid("invalid fallback group".to_owned())); };
        for target in groups.values().flatten() {
            if let FallbackTarget::Parameters(options) = target
                && let Some(name) = options.parameters.keys().find(|name| !allowed.contains(&name.as_str()))
            {
                return Err(Failure::Invalid(format!("{name} cannot be set in a search fallback")));
            }
        }
    }
    Ok(entries)
}
