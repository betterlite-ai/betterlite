use std::collections::BTreeMap;

use betterlite::listener_flags::listener_options;
use betterlite::proxy_cli::listener::parse;
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let flags = parse(&input.args, &input.env).or_value_error()?;
        let listener = listener_options(&flags).or_value_error()?;
        let max_requests = listener.max_requests.map(|limit| {
            json!({
                "limit": limit.limit,
                "jitter": limit.jitter,
            })
        });
        let tls = listener.tls.map(|files| {
            json!({
                "certfile": files.certfile.display().to_string(),
                "keyfile": files.keyfile.display().to_string(),
            })
        });
        Ok(json!({
            "keep_alive_seconds": listener.keep_alive_seconds,
            "limit_concurrency": listener.limit_concurrency,
            "max_requests": max_requests,
            "tls": tls,
        }))
    }
}
