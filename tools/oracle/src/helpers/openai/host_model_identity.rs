use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{self, ResolutionContext, ResolutionRequest};
use betterlite_openai::host_model_identity::defaults::{CLARIFAI, COMPACTIFAI, DATAROBOT, resolve};
use betterlite_openai::host_model_identity::{
    SUPPORTED_OPENAI_PARAMS, clarifai_base_model, clarifai_request_model,
};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use secrecy::{ExposeSecret, SecretString};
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
    Ok(match host {
        IdentityHost::Clarifai => {
            let (attempt_base, attempt_key) = attempt("clarifai", api_base, api_key, env)?;
            let (resolved, key) = resolve(attempt_base.as_deref(), attempt_key.as_ref(), CLARIFAI);
            json!({
                "host": "clarifai",
                "api_base": resolved,
                "api_key": key.as_ref().map(ExposeSecret::expose_secret),
                "supported": SUPPORTED_OPENAI_PARAMS,
                "models": models.iter().map(|model| clarifai_model(model.as_deref())).collect::<Vec<Value>>(),
            })
        }
        IdentityHost::Compactifai => {
            let staged = staged_compactifai_key(api_key, env);
            let (resolved, key) = resolve(api_base, staged.as_ref(), COMPACTIFAI);
            json!({"host": "compactifai", "api_base": resolved, "api_key": key.as_ref().map(ExposeSecret::expose_secret)})
        }
        IdentityHost::Datarobot => {
            let (attempt_base, attempt_key) = attempt("datarobot", api_base, api_key, env)?;
            let (resolved, key) = resolve(attempt_base.as_deref(), attempt_key.as_ref(), DATAROBOT);
            json!({
                "host": "datarobot",
                "api_base": resolved,
                "api_key": key.as_ref().map(ExposeSecret::expose_secret),
                // DataRobotConfig.get_complete_url is str(api_base), including the text form of None
                "complete_url": api_base.unwrap_or("None"),
            })
        }
    })
}

// the router attempt answers the case env through get_llm_provider's provider defaults before prepare reruns them over none
fn attempt(
    provider: &str,
    api_base: Option<&str>,
    api_key: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<(Option<String>, Option<SecretString>), Box<HelperError>> {
    let catalog = ModelCatalog::default();
    let names = BTreeSet::new();
    let context = ResolutionContext {
        catalog: &catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment: env,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let model = format!("{provider}/model");
    let key = api_key.map(SecretString::from);
    let request = ResolutionRequest {
        model: &model,
        custom_llm_provider: None,
        api_base,
        api_key: key.as_ref(),
    };
    let resolved =
        resolution::resolve(&request, &context).map_err(|error| invalid(error.to_string()))?;
    Ok((resolved.api_base, resolved.api_key))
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
