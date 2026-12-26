use std::collections::BTreeMap;

use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::{
    model::{DefaultsProvider, ProviderDefaultsRequest},
    policies::ProviderPolicies,
    resolve::resolve_provider_defaults,
};
use betterlite_models::provider_defaults_b::{
    globals::GlobalCredentials, model::ProviderDefaultsRequest as OtherRequest,
    resolve::resolve_provider_defaults as resolve_other,
};
use betterlite_openai::host_model_identity::defaults::{
    resolve_clarifai, resolve_compactifai, resolve_datarobot,
};
use betterlite_openai::host_model_identity::{
    SUPPORTED_OPENAI_PARAMS, clarifai_base_model, clarifai_request_model,
};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};

use self::reply::ReplyCall;

mod reply;
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    Identity {
        host: IdentityHost,
        api_base: Option<String>,
        api_key: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        models: Vec<Option<String>>,
    },
    Reply(ReplyCall),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum IdentityHost {
    Clarifai,
    Compactifai,
    Datarobot,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        input
            .calls
            .iter()
            .map(|call| match call {
                Call::Identity {
                    host,
                    api_base,
                    api_key,
                    env,
                    models,
                } => identity(host, api_base.as_deref(), api_key.as_deref(), env, models),
                Call::Reply(fields) => reply::reply(fields),
            })
            .collect::<Result<Vec<Value>, Box<HelperError>>>()
            .map(Value::Array)
    }
}

fn invalid(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("InvalidInput"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

fn identity(
    host: &IdentityHost,
    api_base: Option<&str>,
    api_key: Option<&str>,
    env: &BTreeMap<String, String>,
    models: &[Option<String>],
) -> Result<Value, Box<HelperError>> {
    let base = api_base
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let explicit = api_key
        .filter(|value| !value.is_empty())
        .map(SecretString::from);
    Ok(match host {
        IdentityHost::Clarifai => {
            let (resolved, key) = clarifai(base, explicit, env)?;
            json!({
                "host": "clarifai",
                "api_base": resolved,
                "api_key": key.expose_secret(),
                "supported": SUPPORTED_OPENAI_PARAMS,
                "models": models.iter().map(|model| clarifai_model(model.as_deref())).collect::<Vec<Value>>(),
            })
        }
        IdentityHost::Compactifai => {
            let staged = staged_compactifai_key(api_key, env);
            let (resolved, key) = resolve_compactifai(api_base, staged.as_ref());
            json!({"host": "compactifai", "api_base": resolved, "api_key": key.expose_secret()})
        }
        IdentityHost::Datarobot => {
            let (resolved, key) = datarobot(base, explicit, env)?;
            json!({
                "host": "datarobot",
                "api_base": resolved,
                "api_key": key.expose_secret(),
                // DataRobotConfig.get_complete_url is str(api_base), including the text form of None
                "complete_url": api_base.unwrap_or("None"),
            })
        }
    })
}

fn clarifai(
    base: Option<String>,
    explicit: Option<SecretString>,
    env: &BTreeMap<String, String>,
) -> Result<(String, SecretString), Box<HelperError>> {
    let staged = resolve_other(
        OtherRequest {
            provider: ProviderId::Clarifai,
            model: String::new(),
            api_base: base,
            api_key: explicit,
        },
        &GlobalCredentials::default(),
        env,
    )
    .map_err(|error| invalid(error.to_string()))?;
    Ok(resolve_clarifai(
        staged.api_base.as_deref(),
        staged.api_key.as_ref(),
    ))
}

fn datarobot(
    base: Option<String>,
    explicit: Option<SecretString>,
    env: &BTreeMap<String, String>,
) -> Result<(String, SecretString), Box<HelperError>> {
    let staged = resolve_provider_defaults(
        ProviderDefaultsRequest {
            provider: DefaultsProvider::Known(ProviderId::Datarobot),
            model: String::new(),
            api_base: base,
            api_key: explicit,
        },
        env,
        &JSONProviderRegistry::load(),
        &ProviderPolicies::default(),
    )
    .map_err(|error| invalid(error.to_string()))?;
    // Provider defaults already applied the one-pass DataRobot path rewrite.
    Ok(resolve_datarobot(
        staged.api_base.as_deref(),
        staged.api_key.as_ref(),
    ))
}

// the case's env stands in for the credential stage's COMPACTIFAI_API_KEY read, reached only when the call's key is unset or empty
fn staged_compactifai_key(
    api_key: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Option<SecretString> {
    let environment_key = env
        .get("COMPACTIFAI_API_KEY")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    api_key
        .filter(|text| !text.is_empty())
        .or(environment_key)
        .map(SecretString::from)
}

fn clarifai_model(model: Option<&str>) -> Value {
    match (clarifai_base_model(model), clarifai_request_model(model)) {
        (Ok(base), Ok(request_model)) => json!({
            "model": model,
            "ok": true,
            "base_model": base,
            "request_model": request_model,
        }),
        _ => json!({"model": model, "ok": false}),
    }
}
