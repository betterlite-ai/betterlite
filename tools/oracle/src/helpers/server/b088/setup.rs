use std::collections::BTreeMap;
use std::sync::Arc;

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
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server::api::fine_tuning_provider_config::FineTuningProviderConfig;
use betterlite_server::api::fine_tuning_routes::ports::{
    ResolvedModelExecutor, TuningHooks, TuningJob, TuningPage, TuningSdk, TuningState,
};
use betterlite_server::state::proxy_diagnostics;
use betterlite_server_base::auth_context::AuthContext;

use super::fakes::{ExecutorFake, HooksFake, SdkFake};
use super::input::{Call, Caller, ErrorSpec, RouterReply};
use super::world::{Calls, Checker, PreCallFake, TestKey};

const VERSION: &str = "1.105.1";
const JOB: &str = r#"{"id":"ft_a","created_at":1700000000,"error":null,"fine_tuned_model":null,"finished_at":null,"hyperparameters":{"batch_size":null,"learning_rate_multiplier":null,"n_epochs":3},"model":"gpt-4o-mini-2024-07-18","object":"fine_tuning.job","organization_id":"org-1","result_files":[],"seed":null,"status":"queued","trained_tokens":null,"training_file":"file-abc","validation_file":null,"estimated_finish":null,"integrations":null,"metadata":null,"method":null}"#;
const PAGE: &str = r#"{"object":"list","data":[],"has_more":false}"#;

pub(crate) struct World {
    pub(crate) state: Arc<TuningState<TestKey>>,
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

pub(crate) fn default_job(id: &str, model_id: &str) -> Result<TuningJob, Box<HelperError>> {
    let mut fields: JsonMap =
        serde_json::from_str(JOB).map_err(|error| failure(error.to_string()))?;
    fields.insert(String::from("id"), JsonValue::String(id.to_owned()));
    let job = serde_json::from_value(JsonValue::Object(fields))
        .map_err(|error| failure(error.to_string()))?;
    Ok(TuningJob {
        job,
        hidden: hidden(model_id),
    })
}

pub(crate) fn page_map() -> Result<JsonMap, Box<HelperError>> {
    serde_json::from_str(PAGE).map_err(|error| failure(error.to_string()))
}

pub(crate) fn default_page() -> Result<TuningPage, Box<HelperError>> {
    Ok(TuningPage {
        page: page_map()?,
        hidden: hidden("m1"),
    })
}

pub(crate) fn world(call: &Call) -> Result<World, Box<HelperError>> {
    let settings = FineTuningSettings {
        finetune_settings: call.config.clone(),
    };
    let sdk = Arc::new(SdkFake {
        reply: call.sdk,
        error: call.sdk_error.clone().unwrap_or_else(|| ErrorSpec {
            message: String::from("scripted failure"),
            status: 500,
        }),
        calls: Calls::default(),
    });
    let hooks = Arc::new(HooksFake {
        reply: call.hook,
        error: call.hook_error.clone(),
        successes: Calls::default(),
        failures: Calls::default(),
        statuses: Calls::default(),
    });
    let executor = match call.router {
        RouterReply::Absent => None,
        RouterReply::Job | RouterReply::Page | RouterReply::None => Some(Arc::new(ExecutorFake {
            reply: call.router,
            calls: Calls::default(),
        })),
    };
    let state = Arc::new(tuning_state(
        call,
        &settings,
        &sdk,
        &hooks,
        executor.clone(),
    )?);
    Ok(World {
        state,
        sdk,
        executor,
        hooks,
    })
}

fn tuning_state(
    call: &Call,
    settings: &FineTuningSettings,
    sdk: &Arc<SdkFake>,
    hooks: &Arc<HooksFake>,
    executor: Option<Arc<ExecutorFake>>,
) -> Result<TuningState<TestKey>, Box<HelperError>> {
    let sdk_handle: Arc<dyn TuningSdk> = Arc::<SdkFake>::clone(sdk);
    let hooks_handle: Arc<dyn TuningHooks> = Arc::<HooksFake>::clone(hooks);
    let managed = call
        .managed
        .map(|allow| -> Arc<dyn ManagedResourceAccessChecker> { Arc::new(Checker { allow }) });
    let resolved = executor.map(|fake| -> Arc<dyn ResolvedModelExecutor> { fake });
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .map_err(|error| failure(error.to_string()))?;
    Ok(TuningState {
        pre_call: Arc::new(PreCallFake {
            call_id: call.call_id.clone(),
        }),
        sdk: sdk_handle,
        resolved,
        hooks: hooks_handle,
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
