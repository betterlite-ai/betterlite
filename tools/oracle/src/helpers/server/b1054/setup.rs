use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::api::fine_tuning_provider_config::Settings as FineTuningSettings;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server::api::fine_tuning_cancel::ports::{
    CancelJob, CancelState, ResolvedModelExecutor,
};
use betterlite_server::api::fine_tuning_provider_config::FineTuningProviderConfig;
use betterlite_server::state::proxy_diagnostics;
use betterlite_server_base::auth_context::AuthContext;

use super::input::{Call, Caller, ErrorSpec, RouterReply};
use super::world::{Calls, Checker, ExecutorFake, HooksFake, PreCallFake, SdkFake, TestKey};

const VERSION: &str = "1.105.1";
const JOB: &str = r#"{"id":"ft_a","created_at":1700000000,"error":null,"fine_tuned_model":null,"finished_at":null,"hyperparameters":{"batch_size":null,"learning_rate_multiplier":null,"n_epochs":3},"model":"gpt-4o-mini-2024-07-18","object":"fine_tuning.job","organization_id":"org-1","result_files":[],"seed":null,"status":"cancelled","trained_tokens":null,"training_file":"file-abc","validation_file":null,"estimated_finish":null,"integrations":null,"metadata":null,"method":null}"#;
const LOGGING_INIT: &str = r#"{"model":"fixture-model","call_type":"acancel_fine_tuning_job","start_time":"2024-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"function-1","stream":false}"#;

pub(crate) struct World {
    pub(crate) state: Arc<CancelState<TestKey>>,
    pub(crate) sdk: Arc<SdkFake>,
    pub(crate) executor: Option<Arc<ExecutorFake>>,
    pub(crate) hooks: Arc<HooksFake>,
}

fn hidden(model_id: &str) -> JsonMap {
    serde_json::json!({
        "model_id": model_id,
        "cache_key": "cache-1",
        "api_base": "https://provider.test/v1",
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}

pub(crate) fn default_job(id: &str, model_id: &str) -> Result<CancelJob, Box<HelperError>> {
    let mut fields: JsonMap =
        serde_json::from_str(JOB).map_err(|error| failure(error.to_string()))?;
    fields.insert(String::from("id"), JsonValue::String(id.to_owned()));
    let job = serde_json::from_value(JsonValue::Object(fields))
        .map_err(|error| failure(error.to_string()))?;
    Ok(CancelJob {
        job,
        hidden: hidden(model_id),
    })
}

fn sdk_fake(call: &Call) -> Arc<SdkFake> {
    Arc::new(SdkFake {
        reply: call.sdk,
        error: call.sdk_error.clone().unwrap_or(ErrorSpec {
            message: String::from("scripted failure"),
            status: 500,
        }),
        calls: Calls::default(),
    })
}

fn hooks_fake(call: &Call) -> Arc<HooksFake> {
    Arc::new(HooksFake {
        reply: call.hook,
        error: call.hook_error.clone(),
        successes: Calls::default(),
        failures: Calls::default(),
    })
}

fn executor_fake(call: &Call) -> Option<Arc<ExecutorFake>> {
    match call.router {
        RouterReply::Absent => None,
        RouterReply::Job | RouterReply::None => Some(Arc::new(ExecutorFake {
            reply: call.router,
            calls: Calls::default(),
        })),
    }
}

pub(crate) fn world(call: &Call) -> Result<World, Box<HelperError>> {
    let settings = FineTuningSettings {
        finetune_settings: call.config.clone(),
    };
    let sdk = sdk_fake(call);
    let hooks = hooks_fake(call);
    let executor = executor_fake(call);
    let state = Arc::new(cancel_state(
        call,
        &settings,
        &sdk,
        &hooks,
        executor.as_ref(),
    )?);
    Ok(World {
        state,
        sdk,
        executor,
        hooks,
    })
}

fn cancel_state(
    call: &Call,
    settings: &FineTuningSettings,
    sdk: &Arc<SdkFake>,
    hooks: &Arc<HooksFake>,
    executor: Option<&Arc<ExecutorFake>>,
) -> Result<CancelState<TestKey>, Box<HelperError>> {
    let managed = call
        .managed
        .map(|allow| -> Arc<dyn ManagedResourceAccessChecker> { Arc::new(Checker { allow }) });
    let resolved =
        executor.map(|executor| -> Arc<dyn ResolvedModelExecutor> { Arc::clone(executor) });
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .map_err(|error| failure(error.to_string()))?;
    Ok(CancelState {
        pre_call: Arc::new(PreCallFake {
            call_id: call.call_id.clone(),
        }),
        sdk: Arc::clone(sdk),
        resolved,
        hooks: Arc::clone(hooks),
        providers: Arc::new(FineTuningProviderConfig::new(settings)),
        managed_files: managed,
        require_managed_files: call.require_managed_files,
        proxy_diagnostics: Arc::new(proxy_diagnostics::Slot::new(&config)),
        request_body: RequestBodySettings::default(),
        limits: ApiLimits::default(),
        detailed_timing: DetailedTiming::default(),
        version: String::from(VERSION),
    })
}

pub(crate) fn auth_context(caller: &Caller) -> Result<AuthContext, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(
        String::from("api_key"),
        JsonData::String(String::from("sk-test")),
    );
    if let Some(region) = &caller.allowed_model_region {
        fields.insert(
            String::from("allowed_model_region"),
            JsonData::String(region.clone()),
        );
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map_err(|error| failure(error.to_string()))?;
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .map_err(|error| failure(error.to_string()))?;
    principal.source_key = SourceKey(Some(key));
    Ok(AuthContext { principal })
}

pub(crate) fn logging_state() -> Result<LoggingState, Box<HelperError>> {
    let init: LoggingInit =
        serde_json::from_str(LOGGING_INIT).map_err(|error| failure(error.to_string()))?;
    let redactor =
        Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(|error| failure(error.to_string()))?;
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &redactor,
        || String::from("b1054-trace"),
        || Duration::ZERO,
    )
    .map_err(|error| failure(error.to_string()))
}

pub(crate) fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("Internal"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
