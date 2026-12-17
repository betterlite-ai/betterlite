use betterlite_config::sections::policy_engine::Settings;
use betterlite_policy::pipeline::json_value::JsonValue;
use indexmap::IndexMap;
use serde_json::{from_str, to_string};

// B3250's init_policies takes the raw config entries, so the typed records go back to that shape in file order
pub struct PolicyInputs {
    pub policies: IndexMap<String, JsonValue>,
    pub attachments: Vec<JsonValue>,
}

impl TryFrom<&Settings> for PolicyInputs {
    type Error = serde_json::Error;

    fn try_from(settings: &Settings) -> Result<Self, serde_json::Error> {
        let mut policies = IndexMap::with_capacity(settings.policies.len());
        for (policy_name, record) in &settings.policies {
            policies.insert(policy_name.clone(), from_str(&to_string(record)?)?);
        }
        let mut attachments = Vec::with_capacity(settings.policy_attachments.len());
        for record in &settings.policy_attachments {
            attachments.push(from_str(&to_string(record)?)?);
        }
        Ok(Self {
            policies,
            attachments,
        })
    }
}
