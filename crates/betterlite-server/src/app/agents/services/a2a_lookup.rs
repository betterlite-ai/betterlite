use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_provider::a2a_chat::registry::{A2aAgentLookup, RegisteredA2aAgent};
use serde_json::value::RawValue;
use tracing::warn;

// B8100 reads a registered agent by name: its agent_card_params and litellm_params, an absent map as an empty object
#[derive(Clone)]
pub struct RegistryA2aLookup {
    pub registry: Arc<AgentRegistry>,
}

impl A2aAgentLookup for RegistryA2aLookup {
    fn agent_by_name(&self, name: &str) -> Option<RegisteredA2aAgent> {
        let agent = self.registry.get_agent_by_name(name)?;
        let registered = object(&agent.agent_card_params).and_then(|agent_card_params| {
            let litellm_params = match agent.litellm_params.as_ref() {
                Some(params) => object(params)?,
                None => Object::new(),
            };
            Ok(RegisteredA2aAgent {
                agent_card_params,
                litellm_params,
            })
        });
        registered
            .inspect_err(|error| {
                warn!(agent_name = name, error = %error, "the registered agent's params do not read as JSON");
            })
            .ok()
    }
}

// the registry keeps both maps as raw JSON text, the A2A provider reads them as objects
fn object(params: &BTreeMap<String, Box<RawValue>>) -> Result<Object, serde_json::Error> {
    params
        .iter()
        .map(|(key, raw)| serde_json::from_str::<Json>(raw.get()).map(|value| (key.clone(), value)))
        .collect()
}
