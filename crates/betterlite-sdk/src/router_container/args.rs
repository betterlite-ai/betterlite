use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_create_list::{
    ContainerCreateCall, ContainerListCall, DEFAULT_PROVIDER, DEFAULT_TIMEOUT_SECONDS,
};
use betterlite_core::api::container_file_endpoints::call::{
    ContainerFileCall, DEFAULT_TIMEOUT_SECONDS as FILE_TIMEOUT_SECONDS,
};
use betterlite_core::api::container_router_calls::types::ContainerSdkError;
use betterlite_models::controls::json_value::JsonValue as ModelValue;
use betterlite_models::decisions::Json;
use betterlite_openai::containers::container_file_http::request::ParamValue;
use betterlite_openai::openai_base_config::Object;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::DeserializeOwned;

use super::keys::{
    AFTER, API_BASE, API_KEY, API_VERSION, CONTAINER_ID, CUSTOM_LLM_PROVIDER, EXPIRES_AFTER,
    EXTRA_BODY, EXTRA_HEADERS, EXTRA_QUERY, FILE_ID, FILE_IDS, INTEGER, LIMIT, LITELLM_CALL_ID,
    LITELLM_METADATA, MOCK_RESPONSE, NAME, OBJECT, ORDER, QUERY, SECONDS, STRINGS, TEXT, TEXTS,
    TIMEOUT,
};
use crate::call_setup::RequestMap;

// The request map one call reads its keywords from; what no keyword takes stays for the SDK's kwargs
pub(super) struct Arguments {
    pub(super) map: RequestMap,
}

impl Arguments {
    // absent and null both leave a keyword at its declared default, as docs/compatibility.md says
    fn take(&mut self, key: &str) -> Option<Json> {
        match self.map.shift_remove(key) {
            None | Some(Json::Null) => None,
            Some(value) => Some(value),
        }
    }

    pub(super) fn typed<T>(
        &mut self,
        key: &'static str,
        expected: &'static str,
    ) -> Result<Option<T>, ContainerSdkError>
    where
        T: DeserializeOwned,
    {
        let Some(value) = self.take(key) else {
            return Ok(None);
        };
        let refused = |_error: serde_json::Error| ContainerSdkError::Argument {
            key: key.to_owned(),
            expected,
        };
        let encoded = serde_json::to_value(&value).map_err(refused)?;
        serde_json::from_value(encoded).map(Some).map_err(refused)
    }

    fn provider(&mut self) -> Result<String, ContainerSdkError> {
        Ok(self
            .typed(CUSTOM_LLM_PROVIDER, TEXT)?
            .unwrap_or_else(|| DEFAULT_PROVIDER.to_owned()))
    }

    // LiteLLM sends a query value as a string or an integer, so any other value names its key
    fn query(&mut self) -> Result<Option<IndexMap<String, ParamValue>>, ContainerSdkError> {
        let Some(given) = self.typed::<IndexMap<String, Json>>(EXTRA_QUERY, QUERY)? else {
            return Ok(None);
        };
        let mut values = IndexMap::with_capacity(given.len());
        for (name, value) in given {
            let param = match value {
                Json::Text(text) => ParamValue::Text(text),
                Json::Number(number) => ParamValue::Integer(number.as_i64().ok_or_else(|| {
                    ContainerSdkError::Argument {
                        key: name.clone(),
                        expected: INTEGER,
                    }
                })?),
                Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => {
                    return Err(ContainerSdkError::Argument {
                        key: name,
                        expected: QUERY,
                    });
                }
            };
            values.insert(name, param);
        }
        Ok(Some(values))
    }

    fn file_timeout(&mut self) -> Result<Duration, ContainerSdkError> {
        let Some(seconds) = self.typed::<f64>(TIMEOUT, SECONDS)? else {
            return Ok(Duration::from_secs(FILE_TIMEOUT_SECONDS));
        };
        Duration::try_from_secs_f64(seconds).map_err(|_error| ContainerSdkError::Argument {
            key: String::from(TIMEOUT),
            expected: SECONDS,
        })
    }
}

// acreate_container's keywords: name, expires_after and file_ids beside the shared ones
pub(super) fn create_call(map: RequestMap) -> Result<ContainerCreateCall, ContainerSdkError> {
    let mut args = Arguments { map };
    Ok(ContainerCreateCall {
        // name is acreate_container's one required parameter, so a call without it fails before the SDK runs
        name: args
            .typed(NAME, TEXT)?
            .ok_or_else(|| ContainerSdkError::Argument {
                key: String::from(NAME),
                expected: TEXT,
            })?,
        expires_after: args.typed::<Object>(EXPIRES_AFTER, OBJECT)?,
        file_ids: args.typed(FILE_IDS, TEXTS)?,
        timeout: Some(
            args.typed(TIMEOUT, SECONDS)?
                .unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        ),
        api_key: args.typed::<String>(API_KEY, TEXT)?.map(SecretString::from),
        api_base: args.typed(API_BASE, TEXT)?,
        api_version: args.typed(API_VERSION, TEXT)?,
        custom_llm_provider: args.provider()?,
        extra_headers: args.typed::<BTreeMap<String, String>>(EXTRA_HEADERS, STRINGS)?,
        extra_query: args.query()?,
        extra_body: args.typed::<BTreeMap<String, String>>(EXTRA_BODY, STRINGS)?,
        mock_response: args.typed::<Json>(MOCK_RESPONSE, OBJECT)?,
        litellm_metadata: args.typed::<IndexMap<String, ModelValue>>(LITELLM_METADATA, OBJECT)?,
        litellm_call_id: args.typed(LITELLM_CALL_ID, TEXT)?,
        extra: args.map,
    })
}

// alist_containers' keywords: after, limit and order beside the shared ones
pub(super) fn list_call(map: RequestMap) -> Result<ContainerListCall, ContainerSdkError> {
    let mut args = Arguments { map };
    Ok(ContainerListCall {
        after: args.typed(AFTER, TEXT)?,
        limit: args.typed(LIMIT, INTEGER)?,
        order: args.typed(ORDER, TEXT)?,
        timeout: Some(
            args.typed(TIMEOUT, SECONDS)?
                .unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        ),
        api_key: args.typed::<String>(API_KEY, TEXT)?.map(SecretString::from),
        api_base: args.typed(API_BASE, TEXT)?,
        api_version: args.typed(API_VERSION, TEXT)?,
        custom_llm_provider: args.provider()?,
        extra_headers: args.typed::<BTreeMap<String, String>>(EXTRA_HEADERS, STRINGS)?,
        extra_query: args.query()?,
        extra_body: args.typed::<BTreeMap<String, String>>(EXTRA_BODY, STRINGS)?,
        mock_response: args.typed::<Json>(MOCK_RESPONSE, OBJECT)?,
        litellm_metadata: args.typed::<IndexMap<String, ModelValue>>(LITELLM_METADATA, OBJECT)?,
        litellm_call_id: args.typed(LITELLM_CALL_ID, TEXT)?,
        extra: args.map,
    })
}

// the keywords every call on one container takes: the retrieve and delete calls and the file functions
pub(super) fn item_call(map: RequestMap) -> Result<ContainerFileCall, ContainerSdkError> {
    let mut args = Arguments { map };
    Ok(ContainerFileCall {
        container_id: args.typed(CONTAINER_ID, TEXT)?,
        file_id: args.typed(FILE_ID, TEXT)?,
        after: args.typed(AFTER, TEXT)?,
        limit: args.typed(LIMIT, INTEGER)?,
        order: args.typed(ORDER, TEXT)?,
        file: None,
        timeout: Some(args.file_timeout()?),
        api_key: args.typed::<String>(API_KEY, TEXT)?.map(SecretString::from),
        api_base: args.typed(API_BASE, TEXT)?,
        api_version: args.typed(API_VERSION, TEXT)?,
        custom_llm_provider: args.provider()?,
        extra_headers: args.typed::<BTreeMap<String, String>>(EXTRA_HEADERS, STRINGS)?,
        extra_query: args.query()?,
        extra_body: args.typed::<Object>(EXTRA_BODY, OBJECT)?,
        mock_response: args.typed::<Json>(MOCK_RESPONSE, OBJECT)?,
        litellm_call_id: args.typed(LITELLM_CALL_ID, TEXT)?,
        extra: args.map,
    })
}

// the JSON map of the route's data, as the generic call and the executors read it
pub(super) fn request_map(fields: Object) -> Result<RequestMap, ContainerSdkError> {
    let mut map = RequestMap::with_capacity(fields.len());
    for (name, value) in fields {
        let json = serde_json::from_value::<Json>(value).map_err(|_error| {
            ContainerSdkError::Argument {
                key: name.clone(),
                expected: "a JSON value",
            }
        })?;
        map.insert(name, json);
    }
    Ok(map)
}

// the generic call answers with LiteLLM's JSON type; the route reads serde's
pub(super) fn reply_value(json: &Json) -> Result<JsonValue, ContainerSdkError> {
    serde_json::to_value(json).map_err(|_error| ContainerSdkError::Argument {
        key: String::from("reply"),
        expected: "a JSON value",
    })
}
