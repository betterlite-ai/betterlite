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
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum IdentityHost {
    Clarifai,
    Compactifai,
    Datarobot,
}

#[derive(Serialize)]
struct IdentityAnswer<'call> {
    host: &'call IdentityHost,
    api_base: String,
    api_key: &'call str,
    #[serde(skip_serializing_if = "Option::is_none")]
    supported: Option<&'static [&'static str]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    models: Option<Vec<ClarifaiModel<'call>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    complete_url: Option<&'call str>,
}

#[derive(Serialize)]
struct ClarifaiModel<'call> {
    model: Option<&'call str>,
    ok: bool,
    #[serde(flatten)]
    resolved: Option<ResolvedModel>,
}

#[derive(Serialize)]
struct ResolvedModel {
    base_model: Option<String>,
    request_model: Option<String>,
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
    let (resolved, key) = staged_identity(host, base, explicit, env)?;
    let clarifai = matches!(host, IdentityHost::Clarifai);
    let answer = IdentityAnswer {
        host,
        api_base: resolved,
        api_key: key.expose_secret(),
        supported: clarifai.then_some(SUPPORTED_OPENAI_PARAMS),
        models: clarifai.then(|| {
            models
                .iter()
                .map(|model| clarifai_model(model.as_deref()))
                .collect()
        }),
        // DataRobotConfig.get_complete_url uses the original base, including the text form of None.
        complete_url: matches!(host, IdentityHost::Datarobot).then_some(api_base.unwrap_or("None")),
    };
    Ok(serde_json::to_value(answer)?)
}

fn staged_identity(
    host: &IdentityHost,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    env: &BTreeMap<String, String>,
) -> Result<(String, SecretString), Box<HelperError>> {
    Ok(match host {
        IdentityHost::Clarifai => {
            let staged = resolve_other(
                OtherRequest {
                    provider: ProviderId::Clarifai,
                    model: String::new(),
                    api_base,
                    api_key,
                },
                &GlobalCredentials::default(),
                env,
            )
            .map_err(|error| invalid(error.to_string()))?;
            resolve_clarifai(staged.api_base.as_deref(), staged.api_key.as_ref())
        }
        IdentityHost::Datarobot => {
            let staged = resolve_provider_defaults(
                ProviderDefaultsRequest {
                    provider: DefaultsProvider::Known(ProviderId::Datarobot),
                    model: String::new(),
                    api_base,
                    api_key,
                },
                env,
                &JSONProviderRegistry::load(),
                &ProviderPolicies::default(),
            )
            .map_err(|error| invalid(error.to_string()))?;
            // Provider defaults already applied the one-pass DataRobot path rewrite.
            resolve_datarobot(staged.api_base.as_deref(), staged.api_key.as_ref())
        }
        IdentityHost::Compactifai => {
            let staged = api_key.or_else(|| {
                env.get("COMPACTIFAI_API_KEY")
                    .filter(|value| !value.is_empty())
                    .map(|value| SecretString::from(value.as_str()))
            });
            resolve_compactifai(api_base.as_deref(), staged.as_ref())
        }
    })
}

fn clarifai_model(model: Option<&str>) -> ClarifaiModel<'_> {
    let resolved = match (clarifai_base_model(model), clarifai_request_model(model)) {
        (Ok(base_model), Ok(request_model)) => Some(ResolvedModel {
            base_model,
            request_model,
        }),
        _ => None,
    };
    ClarifaiModel {
        model,
        ok: resolved.is_some(),
        resolved,
    }
}
