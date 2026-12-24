#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;

use super::{ChainLink, ChainLinks, MessagesSelectorChain, messages_selector_chain};
use crate::api::messages_native_call::MessagesConfigSelector;
use crate::messages_host_binding::{MessagesHostConfig, NativeHost};

const CLAUDE_MODEL: &str = "claude-3-haiku";
const ARMS: [&str; 6] = [
    "anthropic",
    "bedrock",
    "bedrock_mantle",
    "vertex_ai",
    "azure_ai",
    "github_copilot",
];

type Seen = Arc<Mutex<Vec<&'static str>>>;

#[derive(Debug)]
enum Answer {
    Link(&'static str),
    Host(MessagesHostConfig),
}

struct Probe {
    name: &'static str,
    answers: bool,
    seen: Seen,
}

impl MessagesConfigSelector<Answer> for Probe {
    fn select(&self, _provider: &str, _model: &str) -> Option<Answer> {
        self.seen.lock().unwrap().push(self.name);
        self.answers.then_some(Answer::Link(self.name))
    }
}

// every arm is a probe unless missing, and an answering probe answers for any provider
fn chain(seen: &Seen, answering: &[&str], missing: &[&str]) -> MessagesSelectorChain<Answer> {
    let probe = |name: &'static str| -> Option<ChainLink<Answer>> {
        if missing.contains(&name) {
            return None;
        }
        Some(Box::new(Probe {
            name,
            answers: answering.contains(&name),
            seen: Arc::clone(seen),
        }))
    };
    messages_selector_chain(ChainLinks {
        anthropic: probe("anthropic"),
        bedrock: probe("bedrock"),
        bedrock_mantle: probe("bedrock_mantle"),
        vertex_ai: probe("vertex_ai"),
        azure_ai: probe("azure_ai"),
        github_copilot: probe("github_copilot"),
        host: Answer::Host,
        registry: JSONProviderRegistry::load(),
    })
}

#[test]
fn links_are_asked_in_litellm_order() {
    let seen = Seen::default();
    let answer = chain(&seen, &[], &[]).select("openai", CLAUDE_MODEL);
    assert!(answer.is_none());
    let asked = seen.lock().unwrap().clone();
    assert_eq!(asked, ARMS);
}

#[test]
fn a_missing_arm_keeps_the_others_in_order() {
    let seen = Seen::default();
    let answer = chain(&seen, &[], &["anthropic", "vertex_ai"]).select("openai", CLAUDE_MODEL);
    assert!(answer.is_none());
    let asked = seen.lock().unwrap().clone();
    assert_eq!(
        asked,
        ["bedrock", "bedrock_mantle", "azure_ai", "github_copilot"]
    );
}

#[test]
fn the_first_answer_wins() {
    let seen = Seen::default();
    let answer = chain(&seen, &["bedrock", "vertex_ai"], &[]).select("openai", CLAUDE_MODEL);
    assert!(matches!(answer, Some(Answer::Link("bedrock"))));
    let asked = seen.lock().unwrap().clone();
    assert_eq!(asked, ["anthropic", "bedrock"]);
}

#[test]
fn claude_only_arms_skip_other_models() {
    let seen = Seen::default();
    let answer = chain(&seen, &ARMS, &["anthropic", "bedrock"]).select("openai", "gpt-4o");
    assert!(answer.is_none());
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn the_claude_check_ignores_case() {
    let answer = chain(&Seen::default(), &["vertex_ai"], &[])
        .select("vertex_ai", "Claude-3-5-Sonnet@20240620");
    assert!(matches!(answer, Some(Answer::Link("vertex_ai"))));
}

#[test]
fn the_host_arm_sits_between_azure_and_copilot() {
    let azure = chain(&Seen::default(), &["azure_ai", "github_copilot"], &[])
        .select("deepseek", CLAUDE_MODEL);
    assert!(matches!(azure, Some(Answer::Link("azure_ai"))));
    let host = chain(&Seen::default(), &["github_copilot"], &[]).select("deepseek", CLAUDE_MODEL);
    assert!(matches!(
        host,
        Some(Answer::Host(MessagesHostConfig::Native(
            NativeHost::DeepSeek
        )))
    ));
}

#[test]
fn the_json_tail_answers_after_every_arm() {
    let tail = chain(&Seen::default(), &[], &[]).select("cortecs", CLAUDE_MODEL);
    assert!(matches!(
        tail,
        Some(Answer::Host(MessagesHostConfig::Json(policy))) if policy.descriptor.provider == ProviderId::Cortecs
    ));
    let copilot = chain(&Seen::default(), &["github_copilot"], &[]).select("cortecs", CLAUDE_MODEL);
    assert!(matches!(copilot, Some(Answer::Link("github_copilot"))));
}

#[test]
fn a_non_claude_model_on_a_claude_arm_reaches_the_json_tail() {
    let answering = ["bedrock_mantle", "vertex_ai", "azure_ai", "github_copilot"];
    let answer = chain(&Seen::default(), &answering, &[]).select("cortecs", "gpt-4o");
    assert!(matches!(
        answer,
        Some(Answer::Host(MessagesHostConfig::Json(policy))) if policy.descriptor.provider == ProviderId::Cortecs
    ));
}

#[test]
fn the_json_tail_skips_providers_without_messages() {
    let selector = chain(&Seen::default(), &[], &[]);
    assert!(selector.select("publicai", CLAUDE_MODEL).is_none());
    assert!(selector.select("not-a-provider", CLAUDE_MODEL).is_none());
}
