use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;

use super::types::ContainerCallArgs;

pub const CONTAINER_ID: &str = "container_id";
pub const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";
pub const MODEL: &str = "model";
pub const MODEL_ID: &str = "model_id";
pub const USER_CONFIG: &str = "user_config";

// the provider default the router swaps for the one a managed id names
const OPENAI: &str = "openai";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedContainerId {
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub response_id: String,
}

// B903's _decode_container_id, which the server supplies
pub trait ContainerIdDecoder: Send + Sync {
    fn decode(&self, container_id: &str) -> DecodedContainerId;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerCallPlan {
    Generic {
        model: String,
        passthrough_on_no_deployment: bool,
        args: ContainerCallArgs,
    },
    Direct {
        args: ContainerCallArgs,
    },
}

// Router._init_containers_api_endpoints: a managed or forwarded id picks its deployment, a named model may fall back, the rest call the SDK
#[must_use]
pub fn plan_container_call(
    mut args: ContainerCallArgs,
    wrapper_provider: Option<&str>,
    decoder: &dyn ContainerIdDecoder,
) -> ContainerCallPlan {
    if let Some(provider) = wrapper_provider
        && !args.fields.contains_key(CUSTOM_LLM_PROVIDER)
    {
        args.fields.insert(
            String::from(CUSTOM_LLM_PROVIDER),
            JsonValue::String(provider.to_owned()),
        );
    }
    if let Some(model_id) = decoded_model(&mut args.fields, decoder) {
        args.fields
            .insert(String::from(MODEL), JsonValue::String(model_id.clone()));
        return ContainerCallPlan::Generic {
            model: model_id,
            passthrough_on_no_deployment: false,
            args,
        };
    }
    if let Some(JsonValue::String(requested)) = args.fields.get(MODEL)
        && !requested.trim().is_empty()
    {
        return ContainerCallPlan::Generic {
            model: requested.clone(),
            passthrough_on_no_deployment: true,
            args,
        };
    }
    ContainerCallPlan::Direct { args }
}

// the decode step for a string container_id: the original id and provider go back into the args, and the model id comes out
fn decoded_model(fields: &mut Object, decoder: &dyn ContainerIdDecoder) -> Option<String> {
    let Some(JsonValue::String(container_id)) = fields.get(CONTAINER_ID).cloned() else {
        return None;
    };
    let split = decoder.decode(&container_id);
    if split.response_id != container_id {
        fields.insert(
            String::from(CONTAINER_ID),
            JsonValue::String(split.response_id),
        );
    }
    if let Some(provider) = split.provider.filter(|provider| !provider.is_empty())
        && fields.get(CUSTOM_LLM_PROVIDER) == Some(&JsonValue::String(String::from(OPENAI)))
    {
        fields.insert(
            String::from(CUSTOM_LLM_PROVIDER),
            JsonValue::String(provider),
        );
    }
    let forwarded = match fields.get(MODEL_ID) {
        Some(JsonValue::String(model_id)) if !model_id.trim().is_empty() => {
            Some(model_id.trim().to_owned())
        }
        Some(
            JsonValue::String(_)
            | JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    };
    split
        .model_id
        .filter(|model_id| !model_id.is_empty())
        .or(forwarded)
}
