use std::collections::BTreeMap;
use std::io;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_access::checks::tool_is_granted;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::hook_payloads::ToolArguments;
use betterlite_server_mcp::mcp::tool_precheck::checks::KeyTeamToolAccess;
use betterlite_server_mcp::mcp::tool_precheck::error::PreCheckError;
use betterlite_server_mcp::mcp::tool_precheck::{PreCallCheck, PreCallHookResult, pre_call_check};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::runtime::{Builder, Runtime};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    scenarios: Vec<Scenario>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    server: ServerSpec,
    tool_name: String,
    #[serde(default)]
    arguments: ToolArguments,
    #[serde(default)]
    auth: bool,
    #[serde(default)]
    granted_tools: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerSpec {
    server_id: String,
    name: String,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    spec_path: Option<String>,
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    disallowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pinned_tools: Option<Vec<String>>,
    #[serde(default)]
    allowed_params: Option<BTreeMap<String, Vec<String>>>,
}

// the real ToolAccess reads grants from rows; the case names the decision its rows would reach
struct KernelAccess {
    granted: Option<Vec<String>>,
}

#[async_trait]
impl KeyTeamToolAccess for KernelAccess {
    type Error = io::Error;

    async fn is_tool_allowed_for_server(
        &self,
        tool_name: &str,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, Self::Error> {
        Ok(tool_is_granted(tool_name, self.granted.as_deref()))
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let views = input
            .scenarios
            .iter()
            .map(|scenario| scenario_view(&runtime, scenario))
            .collect::<Result<Vec<Value>, Box<HelperError>>>()?;
        Ok(Value::Array(views))
    }
}

fn scenario_view(runtime: &Runtime, scenario: &Scenario) -> Result<Value, Box<HelperError>> {
    let server = server_record(&scenario.server)?;
    let access = KernelAccess {
        granted: scenario.granted_tools.clone(),
    };
    let auth = scenario
        .auth
        .then(|| UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())))
        .transpose()
        .or_value_error()?;
    let raw_headers: BTreeMap<String, String> = BTreeMap::new();
    let no_names: Vec<String> = Vec::new();
    let header_context = HeaderSanitizeContext {
        upstream_credential_names: &no_names,
        identity_header_names: &no_names,
        custom_key_header_name: None,
        client_side_auth_header_name: "authorization",
    };
    let check = PreCallCheck {
        name: scenario.tool_name.as_str(),
        arguments: &scenario.arguments,
        server_name: server.fields.name.as_str(),
        auth: auth.as_ref(),
        hooks: None,
        access: &access,
        server: &server,
        prefix_policy: PrefixPolicy::default(),
        raw_headers: &raw_headers,
        header_context: &header_context,
        logging: None,
        guardrail_context: None,
    };
    match runtime.block_on(pre_call_check(check)) {
        Ok(result) => result_view(&result),
        Err(error) => denial_view(&error),
    }
}

fn server_record(spec: &ServerSpec) -> Result<MCPServer, Box<HelperError>> {
    let mut record = Map::new();
    record.insert("server_id".to_owned(), json!(spec.server_id));
    record.insert("name".to_owned(), json!(spec.name));
    record.insert("transport".to_owned(), json!("http"));
    record.insert("alias".to_owned(), json!(spec.alias));
    record.insert("server_name".to_owned(), json!(spec.server_name));
    record.insert("spec_path".to_owned(), json!(spec.spec_path));
    record.insert("allowed_tools".to_owned(), json!(spec.allowed_tools));
    record.insert("disallowed_tools".to_owned(), json!(spec.disallowed_tools));
    record.insert("allowed_params".to_owned(), json!(spec.allowed_params));
    if let Some(names) = &spec.pinned_tools {
        let mut pinned = Map::new();
        for name in names {
            pinned.insert(name.clone(), json!({}));
        }
        record.insert("pinned_tools".to_owned(), Value::Object(pinned));
    }
    serde_json::from_value(Value::Object(record)).or_value_error()
}

// with no hooks handle the pre-check only authorizes, and LiteLLM returns an empty result there
fn result_view(result: &PreCallHookResult) -> Result<Value, Box<HelperError>> {
    if *result != PreCallHookResult::default() {
        return Err(Box::new(HelperError {
            class: "B8464".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: "the no-hook pre-check returned a hook modification".to_owned(),
        }));
    }
    Ok(json!({"ok": true, "result": {}}))
}

fn denial_view(error: &PreCheckError<io::Error>) -> Result<Value, Box<HelperError>> {
    let Some(denial) = error.denial() else {
        return Err(Box::new(HelperError {
            class: "B8464".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: format!("the scenario failed outside a denial: {error}"),
        }));
    };
    Ok(json!({
        "ok": false,
        "status": denial.status,
        "detail": denial.detail,
    }))
}
