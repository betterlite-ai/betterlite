use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::ADDRESSED_RESPONSE_ID_FIELD;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use super::super::responses_call;
use crate::api::responses_read_routes::processor::ProviderOperation;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;

pub(super) fn authorize(
    state: &ResponsesReadState,
    context: &AuthContext,
    mut data: JsonMap,
    operation: ProviderOperation,
) -> Result<JsonMap, ResponsesIdSecurityError> {
    let mut decision = IndexMap::new();
    for name in ["response_id", ADDRESSED_RESPONSE_ID_FIELD] {
        if let Some(JsonValue::String(value)) = data.get(name)
            && !value.is_empty()
        {
            decision.insert(String::from(name), DecisionJson::Text(value.clone()));
        }
    }
    state
        .policy
        .authorize(responses_call(operation), &mut decision, &context.principal)?;
    for (name, decision_value) in decision {
        if let DecisionJson::Text(value) = decision_value {
            data.insert(name, JsonValue::String(value));
        }
    }
    Ok(data)
}
