use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::environment::{
    PROJECT_ID, REGION, SPACE_ID, WATSONX_API_BASE, WATSONX_API_KEY, WATSONX_APIKEY,
    WATSONX_DEPLOYMENT_SPACE_ID, WATSONX_IAM_URL, WATSONX_PROJECT_ID, WATSONX_REGION,
    WATSONX_SPACE_ID, WATSONX_TOKEN, WATSONX_URL, WATSONX_ZENAPIKEY, WML_URL, WX_API_KEY,
    WX_PROJECT_ID, WX_REGION, WX_SPACE_ID, WX_URL, WatsonxEnvironment,
};
use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use crate::data_cloud_dispatch::call::CompletionCall;
use crate::data_cloud_dispatch::context::{DispatchContext, EnvironmentSource};
use crate::watsonx_rerank::WatsonxRerankConfig;

use super::context::{ChatContext, ReplacedCall, handler_call};
use super::error::EnterpriseError;

const SECRET_NAMES: [&str; 5] = [
    WX_API_KEY,
    WATSONX_API_KEY,
    WATSONX_APIKEY,
    WATSONX_ZENAPIKEY,
    WATSONX_TOKEN,
];
const TEXT_NAMES: [&str; 14] = [
    WATSONX_API_BASE,
    WATSONX_URL,
    WX_URL,
    WML_URL,
    WATSONX_PROJECT_ID,
    WX_PROJECT_ID,
    PROJECT_ID,
    WATSONX_REGION,
    WX_REGION,
    REGION,
    WATSONX_DEPLOYMENT_SPACE_ID,
    WATSONX_SPACE_ID,
    WX_SPACE_ID,
    SPACE_ID,
];

// every name B5970's WatsonxEnvironment carries, read when the call runs
pub async fn environment(
    source: &EnvironmentSource<'_>,
) -> Result<WatsonxEnvironment, EnterpriseError> {
    let iam_url = source.text(WATSONX_IAM_URL).await?;
    let secrets = read(source, SECRET_NAMES).await?;
    let texts = read(source, TEXT_NAMES).await?;
    Ok(named(
        iam_url,
        secrets,
        texts.map(|value| value.map(|secret| secret.expose_secret().to_owned())),
    ))
}

async fn read<const N: usize>(
    source: &EnvironmentSource<'_>,
    names: [&'static str; N],
) -> Result<[Option<SecretString>; N], EnterpriseError> {
    let mut values = [const { None }; N];
    for (value, name) in values.iter_mut().zip(names) {
        *value = source.secret(name).await?;
    }
    Ok(values)
}

// one literal over every field, so a field added to WatsonxEnvironment stops the build here
fn named(
    watsonx_iam_url: Option<String>,
    [wx_key, watsonx_key, apikey, zen_apikey, token]: [Option<SecretString>; 5],
    [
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
    ]: [Option<String>; 14],
) -> WatsonxEnvironment {
    WatsonxEnvironment {
        watsonx_iam_url,
        wx_api_key: wx_key,
        watsonx_api_key: watsonx_key,
        watsonx_apikey: apikey,
        watsonx_zenapikey: zen_apikey,
        watsonx_token: token,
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
    }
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
