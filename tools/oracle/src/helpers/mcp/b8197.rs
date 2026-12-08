use self::replay::Replay;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::ops_auth::HeaderInput;
use betterlite_server::mcp::ops_listing::backend::DiscoveryKind;
use betterlite_server::mcp::ops_listing::logging::Disabled;
use betterlite_server::mcp::ops_listing::{Operations, Request};
use serde::Deserialize;
use std::time::Duration;
use tokio::runtime::Builder;

mod replay;

pub(crate) struct Op;
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Tools,
    Prompts,
    Resources,
    Templates,
}
#[derive(Deserialize)]
pub(crate) struct Input {
    kind: Kind,
    servers: Vec<Fixture>,
}
#[derive(Deserialize)]
struct Fixture {
    server: MCPServer,
    names: Vec<String>,
    fail: bool,
}

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        runtime.block_on(answer(input))
    }
}

fn operations(input: &Input) -> Operations<Replay<'_>, Replay<'_>, Replay<'_>, Disabled> {
    Operations {
        source: Replay(&input.servers),
        credentials: Replay(&input.servers),
        access: Replay(&input.servers),
        log: Disabled,
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(30),
    }
}

const fn empty_request() -> Request<'static> {
    Request {
        headers: HeaderInput {
            per_server: None,
            fallback: None,
            oauth: None,
            raw: &[],
            auth: None,
            scope: None,
            diagnostics: None,
        },
        names: None,
        client_ip: None,
        root_path: "",
        proxy_mode: false,
    }
}

async fn answer(input: &Input) -> HelperResult {
    let engine = operations(input);
    let request = empty_request();
    let mut names: Vec<String> = match input.kind {
        Kind::Tools => engine
            .tools(&request)
            .await
            .or_value_error()?
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .collect(),
        Kind::Prompts => engine
            .discover(DiscoveryKind::Prompts, &request)
            .await
            .prompts
            .into_iter()
            .map(|item| item.name)
            .collect(),
        Kind::Resources => engine
            .discover(DiscoveryKind::Resources, &request)
            .await
            .resources
            .into_iter()
            .map(|item| item.name)
            .collect(),
        Kind::Templates => engine
            .discover(DiscoveryKind::Templates, &request)
            .await
            .templates
            .into_iter()
            .map(|item| item.name)
            .collect(),
    };
    // LiteLLM takes the server order from a Python set, so both sides sort.
    names.sort();
    serde_json::to_value(names).or_value_error()
}
