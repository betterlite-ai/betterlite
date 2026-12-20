mod client;
use self::client::Replay;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::Section as _;
use betterlite_config::sections::mcp_discovery::Raw;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_mcp::mcp::upstream_auth::Headers;
use betterlite_server_mcp::mcp::upstream_client::{Caller, ClientRequest};
use betterlite_server_mcp::mcp::upstream_discovery::{Discovery, Lists};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::{Arc, atomic::AtomicUsize};
use tokio::runtime::Builder;

#[derive(Deserialize)]
pub(crate) struct Input {
    server: MCPServer,
    calls: Vec<Call>,
    fail: bool,
}
#[derive(Deserialize)]
struct Call {
    user: String,
    key: SecretString,
    header: Option<SecretString>,
    extra: Headers,
    prefix: bool,
}
pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;
        let output = runtime.block_on(replay(input))?;
        Ok(serde_json::to_value(output)?)
    }
}
async fn replay(input: &Input) -> Result<Vec<Vec<String>>, Box<HelperError>> {
    let settings = Raw::default()
        .convert(&BTreeMap::<String, String>::new())
        .or_value_error()?;
    let discovery = Discovery {
        clients: Replay {
            calls: Arc::new(AtomicUsize::new(0)),
            fail: input.fail,
        },
        lists: Lists::new(&settings, Arc::new(TokioClock)).or_value_error()?,
        prefixes: PrefixPolicy::default(),
    };
    let mut results = Vec::new();
    for call in &input.calls {
        results.push(run_call(&discovery, &input.server, call).await?);
    }
    Ok(results)
}

async fn run_call(
    discovery: &Discovery<Replay>,
    server: &MCPServer,
    call: &Call,
) -> Result<Vec<String>, Box<HelperError>> {
    let encoded = SecretString::from(format!(
        r#"{{"user_id":{},"api_key":{}}}"#,
        serde_json::to_string(&call.user)?,
        serde_json::to_string(call.key.expose_secret())?
    ));
    let fields = serde_json::from_str(encoded.expose_secret())?;
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()?;
    let header = call.header.clone().map(AuthValue::Text);
    let request = ClientRequest {
        server,
        mcp_auth_header: header.as_ref(),
        extra_headers: call.extra.clone(),
        stdio_env: None,
        subject_token: None,
        caller: Caller {
            auth: Some(&auth),
            raw_headers: &[],
            client_ip: None,
            root_path: "",
        },
        protocol_override: None,
    };
    let prompts = discovery
        .list_prompts(request, &mut McpContext::default(), call.prefix)
        .await;
    Ok(prompts.into_iter().map(|prompt| prompt.name).collect())
}
