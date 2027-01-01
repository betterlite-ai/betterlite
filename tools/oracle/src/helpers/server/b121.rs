use std::collections::BTreeMap;

use betterlite::listener_flags::{ListenerFlags, listener_options};
use betterlite::proxy_cli::deps::CliIo;
use betterlite::proxy_cli::parse;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::json;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    argv: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let (io, _output, _stderr) = CliIo::buffered();
        let cli = parse(&input.argv, &io).or_config_error()?;
        let flags = ListenerFlags::from_cli(&cli, &input.env).or_config_error()?;
        let listener = listener_options(&flags).or_config_error()?;
        let max_requests = listener
            .max_requests
            .map(|requests| json!({"limit": requests.limit, "jitter": requests.jitter}));
        let tls = listener
            .tls
            .map(|files| json!({"certfile": files.certfile, "keyfile": files.keyfile}));
        Ok(json!({
            "keep_alive_seconds": listener.keep_alive_seconds,
            "limit_concurrency": listener.limit_concurrency,
            "max_requests": max_requests,
            "tls": tls,
        }))
    }
}
