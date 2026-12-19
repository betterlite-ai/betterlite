use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_semantic::Vector;
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    ContextWindowError, SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
    SemanticToolFilterSettings,
};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::runtime::Builder;

mod adapter;

use self::adapter::ScriptedRuntime;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum Input {
    PreCall(PreCallInput),
    Initialize(InitializeInput),
}

#[derive(Deserialize)]
pub(crate) struct PreCallInput {
    enabled: bool,
    embedding_model: String,
    top_k: usize,
    similarity_threshold: f64,
    vectors: HashMap<String, Vector>,
    seed_tools: Vec<ToolSpec>,
    expanded: Vec<Value>,
    request: Map<String, Value>,
    call_type: CallType,
}

#[derive(Clone, Deserialize)]
pub(crate) struct ToolSpec {
    name: String,
    description: String,
}

#[derive(Deserialize)]
pub(crate) struct InitializeInput {
    #[serde(default)]
    config: Option<SemanticToolFilterConfig>,
    #[serde(default)]
    use_router: bool,
}

#[derive(Serialize)]
struct PreCallReport {
    data: Map<String, Value>,
    headers: Option<BTreeMap<String, String>>,
}

#[derive(Serialize)]
struct InitializeReport {
    initialized: bool,
    settings: Option<SettingsReport>,
    has_tool_router: bool,
}

#[derive(Serialize)]
struct SettingsReport {
    embedding_model: String,
    top_k: usize,
    similarity_threshold: f64,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(run_operation(input))
    }
}

async fn run_operation(input: &Input) -> HelperResult {
    match input {
        Input::PreCall(case) => pre_call(case).await,
        Input::Initialize(case) => initialize(case).await,
    }
}

async fn pre_call(case: &PreCallInput) -> HelperResult {
    let settings = SemanticToolFilterSettings {
        enabled: case.enabled,
        embedding_model: case.embedding_model.clone(),
        top_k: case.top_k,
        similarity_threshold: case.similarity_threshold,
    };
    let runtime = Arc::new(ScriptedRuntime::new(
        case.vectors.clone(),
        case.seed_tools.clone(),
        case.expanded.clone(),
    ));
    let index = runtime.build_index(&settings).await.or_value_error()?;
    let hook = SemanticToolFilterHook {
        settings,
        index,
        runtime,
    };
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).or_value_error()?;
    let mut data = case.request.clone();
    hook.pre_call(&principal, &mut data, HookCallType::Known(case.call_type))
        .await
        .map_err(http_exception)?;
    let headers = SemanticToolFilterHook::response_headers(&data);
    let report = PreCallReport {
        data,
        headers: if headers.is_empty() {
            None
        } else {
            Some(headers)
        },
    };
    Ok(serde_json::to_value(report)?)
}

async fn initialize(case: &InitializeInput) -> HelperResult {
    let runtime = Arc::new(ScriptedRuntime::new(HashMap::new(), Vec::new(), Vec::new()));
    let port: Arc<dyn SemanticFilterRuntime> = runtime;
    let router = case.use_router.then_some(port);
    let hook =
        SemanticToolFilterHook::initialize_from_config(case.config.as_ref(), router.as_ref()).await;
    let report = match hook {
        Some(initialized_hook) => {
            let has_tool_router = initialized_hook.index.is_ready().await;
            InitializeReport {
                initialized: true,
                settings: Some(SettingsReport {
                    embedding_model: initialized_hook.settings.embedding_model.clone(),
                    top_k: initialized_hook.settings.top_k,
                    similarity_threshold: initialized_hook.settings.similarity_threshold,
                }),
                has_tool_router,
            }
        }
        None => InitializeReport {
            initialized: false,
            settings: None,
            has_tool_router: false,
        },
    };
    Ok(serde_json::to_value(report)?)
}

fn http_exception(error: ContextWindowError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "HTTPException".to_owned(),
        status: Some(400),
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message: error.message,
    })
}
