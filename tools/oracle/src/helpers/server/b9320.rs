use std::collections::BTreeMap;

use betterlite_config::sections::policy_engine::decode_policy_settings;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_policy::registry::{RawPolicy, parse_policy};
use betterlite_policy::values::{Policy, PolicyAttachment};
use betterlite_server_ops::policy_runtime::config::PolicyInputs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_str, to_string, to_value, to_vec};

#[derive(Deserialize)]
pub(crate) struct Input {
    config: Value,
}

// LiteLLM's registries keep the config's insertion order, so the policies travel as [name, policy] pairs
#[derive(Serialize)]
struct Projection {
    policies: Vec<(String, Policy)>,
    attachments: Vec<PolicyAttachment>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let source = to_vec(&input.config).or_value_error()?;
        let settings =
            decode_policy_settings(&source, &BTreeMap::<String, String>::new()).or_value_error()?;
        let inputs = PolicyInputs::try_from(&settings).or_value_error()?;
        let mut policies = Vec::with_capacity(inputs.policies.len());
        for (policy_name, value) in &inputs.policies {
            let raw: RawPolicy = from_str(&to_string(value).or_value_error()?).or_value_error()?;
            let policy = parse_policy(policy_name, raw).or_value_error()?;
            policies.push((policy_name.clone(), policy));
        }
        let mut attachments = Vec::with_capacity(inputs.attachments.len());
        for value in &inputs.attachments {
            attachments.push(from_str(&to_string(value).or_value_error()?).or_value_error()?);
        }
        to_value(Projection {
            policies,
            attachments,
        })
        .or_value_error()
    }
}
