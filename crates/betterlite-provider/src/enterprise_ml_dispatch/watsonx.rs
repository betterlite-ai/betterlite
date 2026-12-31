use std::collections::BTreeMap;

use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::environment::{self as names, WatsonxEnvironment};
use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use crate::data_cloud_dispatch::call::CompletionCall;
use crate::data_cloud_dispatch::context::{DispatchContext, EnvironmentSource};
use crate::watsonx_rerank::WatsonxRerankConfig;

use super::context::{ChatContext, ReplacedCall, handler_call};
use super::error::EnterpriseError;

const NAMES: [&str; 20] = [
    names::WATSONX_IAM_URL,
    names::WX_API_KEY,
    names::WATSONX_API_KEY,
    names::WATSONX_APIKEY,
    names::WATSONX_ZENAPIKEY,
    names::WATSONX_TOKEN,
    names::WATSONX_API_BASE,
    names::WATSONX_URL,
    names::WX_URL,
    names::WML_URL,
    names::WATSONX_PROJECT_ID,
    names::WX_PROJECT_ID,
    names::PROJECT_ID,
    names::WATSONX_REGION,
    names::WX_REGION,
    names::REGION,
    names::WATSONX_DEPLOYMENT_SPACE_ID,
    names::WATSONX_SPACE_ID,
    names::WX_SPACE_ID,
    names::SPACE_ID,
];

// every name B5970's WatsonxEnvironment carries, read when the call runs
pub async fn environment(
    source: &EnvironmentSource<'_>,
) -> Result<WatsonxEnvironment, EnterpriseError> {
    let mut found = BTreeMap::new();
    for name in NAMES {
        if let Some(value) = source.secret(name).await? {
            found.insert(name, value);
        }
    }
    let mut text = |name: &str| {
        found
            .remove(name)
            .map(|value| value.expose_secret().to_owned())
    };
    let watsonx_iam_url = text(names::WATSONX_IAM_URL);
    let watsonx_api_base = text(names::WATSONX_API_BASE);
    let watsonx_url = text(names::WATSONX_URL);
    let wx_url = text(names::WX_URL);
    let wml_url = text(names::WML_URL);
    let watsonx_project_id = text(names::WATSONX_PROJECT_ID);
    let wx_project_id = text(names::WX_PROJECT_ID);
    let project_id = text(names::PROJECT_ID);
    let watsonx_region = text(names::WATSONX_REGION);
    let wx_region = text(names::WX_REGION);
    let region = text(names::REGION);
    let watsonx_deployment_space_id = text(names::WATSONX_DEPLOYMENT_SPACE_ID);
    let watsonx_space_id = text(names::WATSONX_SPACE_ID);
    let wx_space_id = text(names::WX_SPACE_ID);
    let space_id = text(names::SPACE_ID);
    Ok(WatsonxEnvironment {
        watsonx_iam_url,
        wx_api_key: found.remove(names::WX_API_KEY),
        watsonx_api_key: found.remove(names::WATSONX_API_KEY),
        watsonx_apikey: found.remove(names::WATSONX_APIKEY),
        watsonx_zenapikey: found.remove(names::WATSONX_ZENAPIKEY),
        watsonx_token: found.remove(names::WATSONX_TOKEN),
        watsonx_api_base,
        watsonx_url,
        wx_url,
        wml_url,
        watsonx_project_id,
        wx_project_id,
        project_id,
        watsonx_region,
        wx_region,
        region,
        watsonx_deployment_space_id,
        watsonx_space_id,
        wx_space_id,
        space_id,
    })
}

// an absent or null value takes the next default, and an explicit text is used as given, empty included
fn field_text(
    value: Option<&Json>,
    field: &'static str,
) -> Result<Option<String>, EnterpriseError> {
    let Some(stored) = value else {
        return Ok(None);
    };
    if let Json::Text(text) = stored {
        return Ok(Some(text.clone()));
    }
    if matches!(stored, Json::Null) {
        return Ok(None);
    }
    Err(EnterpriseError::FieldType { field })
}

// an absent or null credentials key takes the other name, and a present object is read as the overrides
fn field_object(
    value: Option<&Json>,
    field: &'static str,
) -> Result<Option<Object>, EnterpriseError> {
    match value {
        Some(Json::Object(fields)) => Ok(Some(fields.clone())),
        None | Some(Json::Null) => Ok(None),
        Some(_) => Err(EnterpriseError::FieldType { field }),
    }
}

// api_key or popped apikey or WATSONX_APIKEY, WATSONX_API_KEY, WX_API_KEY
async fn text_api_key(
    base: &DispatchContext<'_>,
    params: &mut Object,
) -> Result<Option<SecretString>, EnterpriseError> {
    if let Some(stored) = base.api_key {
        return Ok(Some(SecretString::from(stored.expose_secret().to_owned())));
    }
    if let Some(value) = field_text(params.shift_remove("apikey").as_ref(), "apikey")? {
        return Ok(Some(SecretString::from(value)));
    }
    for name in ["WATSONX_APIKEY", "WATSONX_API_KEY", "WX_API_KEY"] {
        if let Some(value) = base.env.secret(name).await? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

// api_base or the three pops, else WATSONX_API_BASE, WATSONX_URL, WX_URL, WML_URL
async fn text_api_base(
    base: &DispatchContext<'_>,
    params: &mut Object,
) -> Result<Option<String>, EnterpriseError> {
    if let Some(value) = base.api_base {
        return Ok(Some(value.to_owned()));
    }
    // the inner pop runs first, so all three leave the params even when url wins
    let base_url = field_text(params.shift_remove("base_url").as_ref(), "base_url")?;
    let api_base = field_text(params.shift_remove("api_base").as_ref(), "api_base")?;
    let url = field_text(params.shift_remove("url").as_ref(), "url")?;
    if let Some(value) = url.or(api_base).or(base_url) {
        return Ok(Some(value));
    }
    for name in ["WATSONX_API_BASE", "WATSONX_URL", "WX_URL", "WML_URL"] {
        if let Some(value) = base.env.text(name).await? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

// both credential names are popped, and a present wx_credentials keeps watsonx_credentials from winning
fn text_credentials(
    params: &mut Object,
    api_key: &mut Option<SecretString>,
    api_base: &mut Option<String>,
) -> Result<(), EnterpriseError> {
    let nested = field_object(
        params.shift_remove("watsonx_credentials").as_ref(),
        "watsonx_credentials",
    )?;
    let wx = field_object(
        params.shift_remove("wx_credentials").as_ref(),
        "wx_credentials",
    )?;
    let Some(fields) = wx.or(nested) else {
        return Ok(());
    };
    if let Some(value) = field_text(fields.get("url"), "url")? {
        *api_base = Some(value);
    }
    let key = match field_text(fields.get("apikey"), "apikey")? {
        Some(value) => Some(value),
        None => field_text(fields.get("api_key"), "api_key")?,
    };
    if let Some(value) = key {
        *api_key = Some(SecretString::from(value));
    }
    let token = match field_text(fields.get("token"), "token")? {
        Some(value) => Some(value),
        None => field_text(fields.get("watsonx_token"), "watsonx_token")?,
    };
    if let Some(value) = token {
        params.insert(String::from("token"), Json::Text(value));
    }
    Ok(())
}

// _complete_watsonx_text: the key, base and credentials chains, popping the keys it reads like the dict pops
pub async fn text_call(context: &ChatContext<'_>) -> Result<CompletionCall, EnterpriseError> {
    let base = &context.base;
    let mut params: Object = base.optional_params.clone();
    let mut api_key = text_api_key(base, &mut params).await?;
    let mut api_base = text_api_base(base, &mut params).await?;
    text_credentials(&mut params, &mut api_key, &mut api_base)?;
    Ok(handler_call(
        base,
        ReplacedCall {
            optional_params: params,
            api_key,
            api_base,
            provider: "watsonx_text",
            headers: base.headers.cloned(),
        },
    ))
}

// the watsonx rerank selection returns B5842's config over B5970's auth
#[must_use]
pub const fn rerank_config<T>(auth: &WatsonxAuth<T>) -> WatsonxRerankConfig<'_, T> {
    WatsonxRerankConfig {
        auth,
        new_id: Uuid::new_v4,
    }
}
