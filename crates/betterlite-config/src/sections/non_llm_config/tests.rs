#![cfg(test)]

use betterlite_reporting::safe_proxy_config::ConfigValue;
use std::collections::BTreeMap;

use crate::loader::ConfigLoader;

#[test]
fn top_level_non_llm_values_are_claimed_and_preserved() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load(
            "agents:\n  - agent_name: alpha\n    agent_card_params:\n      model: gpt-4o\nagent_list:\n  - agent_name: beta\n    agent_card_params:\n      model: claude-sonnet-5-5\ndefault_vertex_config:\n  vertex_project: test-project\n  vertex_location: us-central1\n",
        )
        .unwrap();
    let settings = &config.sections.non_llm_config;
    assert!(matches!(
        settings.agents.as_ref(),
        Some(ConfigValue::List(_))
    ));
    assert!(matches!(
        settings.agent_list.as_ref(),
        Some(ConfigValue::List(_))
    ));
    assert!(matches!(
        settings.default_vertex_config.as_ref(),
        Some(ConfigValue::Object(_))
    ));
}
