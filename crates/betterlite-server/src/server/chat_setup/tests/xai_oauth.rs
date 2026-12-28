use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use super::super::chat_executor;

// merged_request also feeds the OpenAI body, so only an xAI or Mistral deployment keeps litellm_params.use_xai_oauth
#[test]
fn only_xai_deployments_keep_the_oauth_flag() {
    let yaml = "\
model_list:
  - model_name: grok
    litellm_params:
      model: xai/grok-4
      use_xai_oauth: true
  - model_name: gpt
    litellm_params:
      model: openai/gpt-4o
      api_key: k
      use_xai_oauth: true
  - model_name: plain-grok
    litellm_params:
      model: xai/grok-3
";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let flags: Vec<bool> = chat
        .deployments
        .iter()
        .map(|deployment| deployment.use_xai_oauth)
        .collect();
    assert_eq!(flags, vec![true, false, false]);
}
