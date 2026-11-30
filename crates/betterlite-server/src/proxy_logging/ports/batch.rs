use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_batch_guardrails::hook::{
    GuardrailsOnlyPreCall, PreCallInput, RaisedGuardrail,
};
use betterlite_core::api::file_batch_guardrails::record_json::text::RecordText;
use betterlite_core::api::file_batch_guardrails::record_json::{RecordJson, RecordObject};
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;

use crate::guardrails::callback_caps::errors::ProxyHookError;

// the stand-in a batch record's lone surrogate takes once it passes through serde_json
const REPLACEMENT: char = '\u{FFFD}';

pub trait GuardrailsOnlyPreCallPort: Send + Sync {
    fn has_pre_call_guardrails(&self) -> bool;

    fn pre_call<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: JsonMap,
        call_type: CallType,
        guardrails_only: bool,
    ) -> BoxFuture<'call, Result<JsonMap, ProxyHookError>>;
}

pub struct GuardrailsOnlyPreCallAdapter {
    pub port: Arc<dyn GuardrailsOnlyPreCallPort>,
}

impl GuardrailsOnlyPreCallAdapter {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B1023's batch scan asks the adapter this first
    pub fn has_pre_call_guardrails(&self) -> bool {
        self.port.has_pre_call_guardrails()
    }
}

#[async_trait]
impl GuardrailsOnlyPreCall for GuardrailsOnlyPreCallAdapter {
    type Failure = ProxyHookError;

    async fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<RecordObject, Self::Failure> {
        let original = input.data;
        let body = object_to_json(&original)?;
        let answered = self
            .port
            .pre_call(
                input.user_api_key_dict,
                body.clone(),
                input.call_type,
                input.guardrails_only,
            )
            .await?;
        // an untouched body keeps its own number literals and surrogate escapes
        if answered == body {
            return Ok(original);
        }
        let RecordJson::Object(members) = value_from_json(&answered) else {
            return Err(ProxyHookError::Other(
                "the guardrail chain returned a batch record that is not an object".to_owned(),
            ));
        };
        Ok(members)
    }
}

// The PyJSON view the pre-call hook reads; a lone surrogate takes the replacement character
fn object_to_json(record: &RecordObject) -> Result<JsonMap, ProxyHookError> {
    record
        .iter()
        .map(|(key, value)| Ok((key.replaced(REPLACEMENT), value_to_json(value)?)))
        .collect()
}

fn value_to_json(value: &RecordJson) -> Result<JsonValue, ProxyHookError> {
    match value {
        RecordJson::Null => Ok(JsonValue::Null),
        RecordJson::Bool(flag) => Ok(JsonValue::Bool(*flag)),
        RecordJson::Number(literal) => literal.parse::<JsonValue>().map_err(|_error| {
            ProxyHookError::Other(format!(
                "the batch record holds a number JSON cannot carry: {literal}"
            ))
        }),
        RecordJson::Text(text) => Ok(JsonValue::String(text.replaced(REPLACEMENT))),
        RecordJson::List(items) => Ok(JsonValue::Array(
            items.iter().map(value_to_json).collect::<Result<_, _>>()?,
        )),
        RecordJson::Object(members) => object_to_json(members).map(JsonValue::Object),
    }
}

fn value_from_json(value: &JsonValue) -> RecordJson {
    let members = match value {
        JsonValue::Null => return RecordJson::Null,
        JsonValue::Bool(flag) => return RecordJson::Bool(*flag),
        JsonValue::Number(number) => return RecordJson::Number(number.to_string()),
        JsonValue::String(text) => return RecordJson::Text(RecordText::from(text.as_str())),
        JsonValue::Array(items) => {
            return RecordJson::List(items.iter().map(value_from_json).collect());
        }
        JsonValue::Object(members) => members,
    };
    let mut object = RecordObject::new();
    for (key, item) in members {
        drop(object.insert(RecordText::from(key.as_str()), value_from_json(item)));
    }
    RecordJson::Object(object)
}

impl RaisedGuardrail for ProxyHookError {
    fn blocked_content(&self) -> Option<bool> {
        let Self::GuardrailRaised {
            blocked_content, ..
        } = self
        else {
            return None;
        };
        Some(*blocked_content)
    }

    // betterlite never records an explicit Python __cause__ on these errors
    fn has_cause(&self) -> bool {
        false
    }

    fn is_intervention(&self) -> bool {
        match self {
            Self::Http { status, .. } => matches!(status, 400 | 403 | 422),
            Self::GuardrailRaised { .. }
            | Self::SensitiveDataRoute(_)
            | Self::ModifyResponse(_) => true,
            Self::Proxy(_) | Self::RejectedRequest { .. } | Self::Other(_) => false,
        }
    }

    fn guardrail_name(&self) -> Option<&str> {
        match self {
            Self::GuardrailRaised { guardrail_name, .. } => guardrail_name.as_deref(),
            Self::SensitiveDataRoute(route) => route.guardrail_name.as_deref(),
            Self::ModifyResponse(error) => error.guardrail_name.as_deref(),
            Self::Http { .. } | Self::Proxy(_) | Self::RejectedRequest { .. } | Self::Other(_) => {
                None
            }
        }
    }

    fn detail_guardrail_name(&self) -> Option<&str> {
        None
    }
}
