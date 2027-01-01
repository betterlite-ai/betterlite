use std::mem::take;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;

use crate::state::ServerState;
use crate::state::request_setup::snapshot;

// A credential can change between attempts, and explicit deployment values take precedence.
pub(crate) fn load_credentials(state: &ServerState, fields: &mut RequestMap) {
    let Some(name) = text(fields, "litellm_credential_name") else {
        return;
    };
    let Some(item) = state.shared.credentials.find_credential(name) else {
        tracing::warn!(credential_name = name, "no matching credential found");
        return;
    };
    for (key, value) in declared_order(state, name, snapshot(&[item]).values(name)) {
        fields.entry(key).or_insert(value);
    }
}

// The credential stores sort nested maps, but LiteLLM sends a credential's extra_headers in the order config.yaml wrote them.
pub(super) fn declared_order(
    state: &ServerState,
    name: &str,
    mut values: JsonObject,
) -> JsonObject {
    if let Some(Json::Object(headers)) = values.get_mut("extra_headers")
        && let Some(written) = written_headers(state, name)
    {
        let mut ordered = JsonObject::new();
        for key in written.keys() {
            if let Some((header, value)) = headers.shift_remove_entry(key) {
                ordered.insert(header, value);
            }
        }
        ordered.extend(take(headers));
        *headers = ordered;
    }
    values
}

fn written_headers<'document>(
    state: &'document ServerState,
    name: &str,
) -> Option<&'document ConfigObject> {
    let ConfigValue::List(items) = state.config.document.values.get("credential_list")? else {
        return None;
    };
    let entry = items.iter().find_map(|item| {
        let ConfigValue::Object(fields) = item else {
            return None;
        };
        let Some(ConfigValue::Text(found)) = fields.get("credential_name") else {
            return None;
        };
        (found == name).then_some(fields)
    })?;
    let ConfigValue::Object(values) = entry.get("credential_values")? else {
        return None;
    };
    let ConfigValue::Object(headers) = values.get("extra_headers")? else {
        return None;
    };
    Some(headers)
}
