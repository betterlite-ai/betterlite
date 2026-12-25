use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use betterlite_guardrails::generic_guardrail_contracts::GuardrailMessage;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_registry::callback::{
    CallbackScoping, CallbackSpec, GuardrailCallback,
};
use betterlite_guardrails::guardrail_registry::integrations::CompressionKind;
use betterlite_guardrails::headroom::headroom_compression::{HeadroomGuardrail, HeadroomRuntime};
use betterlite_guardrails::headroom_settings::{
    HeadroomSettings, UnreachableFallback, resolve_timeout,
};
use betterlite_http::proxy::base_builder;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_oracle_runner::case::UpstreamAnswer;
use betterlite_oracle_runner::mock::MockProvider;
use betterlite_oracle_runner::routing_mock_scripts::MockScript;
use betterlite_router::auto_router_compression::routing::{
    Initialized, ReadThrough, messages_for_routing,
};
use betterlite_router::auto_router_compression::{
    Context, Markers, active_compression, arm_pre_call, policy_for_model,
    policy_from_litellm_params,
};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Row {
    model_name: String,
    litellm_params: JsonObject,
}

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Normalize {
        params: Vec<JsonObject>,
    },
    Resolve {
        model_list: Vec<Row>,
        model: String,
        tags: Vec<String>,
    },
    Arm {
        model_list: Vec<Row>,
        model: String,
        active: Vec<String>,
        requested: Vec<String>,
    },
    Route {
        params: JsonObject,
        active: String,
        messages: Vec<GuardrailMessage>,
        compressed: Vec<GuardrailMessage>,
    },
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::Normalize { params } => {
                let decisions: Vec<_> = params.iter().map(policy_from_litellm_params).collect();
                Ok(json!(decisions))
            }
            Input::Resolve {
                model_list,
                model,
                tags,
            } => {
                let catalog = catalog(model_list);
                let source = Markers {
                    catalog: &catalog,
                    aliases: BTreeMap::new(),
                    authority: Authority::default(),
                };
                let policy = policy_for_model(Some(&source), model, tags).or_value_error()?;
                Ok(json!(policy))
            }
            Input::Arm {
                model_list,
                model,
                active,
                requested,
            } => arm(model_list, model, active, requested),
            Input::Route {
                params,
                active,
                messages,
                compressed,
            } => route(params, active, messages, compressed),
        }
    }
}

fn catalog(rows: &[Row]) -> DeploymentCatalog {
    let mut snapshot = DeploymentCatalog::default();
    for row in rows {
        snapshot.push(DeploymentSpec {
            model_name: row.model_name.clone(),
            litellm_params: row.litellm_params.clone(),
            model_info: JsonObject::new(),
            extra: JsonObject::new(),
        });
    }
    snapshot
}

fn callback(name: &str) -> Result<GuardrailCallback, Box<HelperError>> {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), true).or_config_error()?;
    base.settings.guardrail_name = Some(name.to_owned());
    Ok(GuardrailCallback {
        base,
        spec: CallbackSpec::Compression(CompressionKind::Headroom),
        scoping: CallbackScoping::default(),
    })
}

fn arm(rows: &[Row], model: &str, active: &[String], requested: &[String]) -> HelperResult {
    let snapshot = catalog(rows);
    let source = Markers {
        catalog: &snapshot,
        aliases: BTreeMap::new(),
        authority: Authority::default(),
    };
    let guards = active
        .iter()
        .map(|name| callback(name))
        .collect::<Result<Vec<_>, _>>()?;
    let mut data = JsonMap::from_iter([
        ("model".to_owned(), json!(model)),
        ("metadata".to_owned(), json!({"guardrails":requested})),
    ]);
    let mut context = Context::default();
    arm_pre_call(
        &mut context,
        Some(&source),
        &mut data,
        active_compression(&guards),
    )
    .or_value_error()?;
    Ok(json!({
        "requested":data.get("metadata").and_then(|metadata|metadata.get("guardrails")),
        "suppressed":context.suppressed_guardrails,
        "armed":context.model_hop_armed,
    }))
}

struct Registry {
    callback: Arc<GuardrailCallback>,
    guard: Arc<HeadroomGuardrail>,
}

impl ReadThrough for Registry {
    type Guard = HeadroomGuardrail;
    fn initialized(
        &self,
        name: &str,
    ) -> impl Future<Output = Option<Initialized<Self::Guard>>> + Send {
        let found =
            (self.callback.base.settings.guardrail_name.as_deref() == Some(name)).then(|| {
                Initialized {
                    callback: Arc::clone(&self.callback),
                    guard: Arc::clone(&self.guard),
                }
            });
        ready(found)
    }
}

fn registry(active: &str, api_base: String) -> Result<Registry, Box<HelperError>> {
    let settings = HeadroomSettings {
        api_base,
        api_key: None,
        model: None,
        unreachable_fallback: UnreachableFallback::FailClosed,
        timeout: resolve_timeout(None),
        ccr_retrieval: true,
    };
    let guard = HeadroomGuardrail::new(
        Some(active.to_owned()),
        settings,
        Box::new(|connect| base_builder().connect_timeout(connect).build()),
        HeadroomRuntime {
            clock: Box::new(|| Duration::ZERO),
            wall: || UNIX_EPOCH,
            new_id: Uuid::nil,
            event_hook: None,
        },
    )
    .or_config_error()?;
    Ok(Registry {
        callback: Arc::new(callback(active)?),
        guard: Arc::new(guard),
    })
}

fn route(
    params: &JsonObject,
    active: &str,
    messages: &[GuardrailMessage],
    compressed: &[GuardrailMessage],
) -> HelperResult {
    let answers = [UpstreamAnswer {
        status: 200,
        headers: BTreeMap::new(),
        body: Some(json!({"messages": compressed})),
        events: None,
    }];
    let script = MockScript::try_from(answers.as_slice()).or_value_error()?;
    let mock = MockProvider::start(script).or_config_error()?;
    let lookup = registry(active, mock.base_url.clone())?;
    let policy = policy_from_litellm_params(params);
    let routed = Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(messages_for_routing(
            &lookup,
            policy.as_ref(),
            Some(messages),
            None,
        ));
    let calls = mock.finish().or_config_error()?;
    let paths: Vec<_> = calls.iter().map(|call| &call.request.path).collect();
    let result = routed.or_value_error()?;
    Ok(json!({"paths": paths, "messages": result}))
}
