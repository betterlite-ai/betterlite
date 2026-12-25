use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::support::{
    Harness, PromptLeg, chat_request, deployment, hidden_param, lock, model_of, object, settings,
    text,
};
use crate::call_setup::RequestMap;
use crate::router_completion::ORIGINAL_FUNCTION;
use crate::router_completion::ports::FallbackRuns;
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};

// A walk that sends a failed attempt to the backup group once, standing in for B310's chain.
struct BackupWalk;

#[async_trait]
impl FallbackRuns for BackupWalk {
    fn update(&self, _model: &str, _request: &mut RequestMap) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        let mut backup = run.request.clone();
        if let Ok(answer) = attempt.call(run.request).await {
            return Ok(answer);
        }
        backup.insert(String::from("model"), text("backup"));
        attempt.call(backup).await
    }

    async fn run_sync(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("the prompt factory has no blocking leg"))
    }
}

fn called_models(harness: &Harness) -> Vec<Option<String>> {
    lock(&harness.async_target.seen)
        .iter()
        .map(|request| model_of(request).map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn direct_leg_calls_target_once() {
    let harness = Harness::new(settings(), deployment("group", "openai/gpt-4o"));
    lock(&harness.prompts.managed).push(String::from("group"));
    *lock(&harness.prompts.leg) = PromptLeg::Direct;
    let mut call = chat_request("group");
    let info = object(&[("id", text("prompt-dep"))]);
    call.insert(String::from("model_info"), Json::Object(info));
    call.insert(String::from("api_base"), text("https://direct.example"));
    let answer = harness.router.acompletion(call, None, None).await.unwrap();
    let factory = lock(&harness.prompts.factory_requests).clone();
    let handed = factory.first().unwrap();
    assert_eq!(handed.get(ORIGINAL_FUNCTION), Some(&text("_acompletion")));
    let seen = lock(&harness.async_target.seen).clone();
    assert_eq!(seen.len(), 1);
    let sent = seen.first().unwrap();
    assert!(!sent.contains_key(ORIGINAL_FUNCTION));
    assert_eq!(model_of(sent), Some("group"));
    assert!(lock(&harness.routing.selections).is_empty());
    assert!(lock(&harness.fallbacks.runs).is_empty());
    assert_eq!(*lock(&harness.compaction.begun), vec!["chat"]);
    let AsyncAnswer::Response(body) = answer else {
        panic!("the direct leg answers with the target's response");
    };
    assert_eq!(hidden_param(&body, "model_id"), Some(text("prompt-dep")));
    let base = Some(text("https://direct.example"));
    assert_eq!(hidden_param(&body, "api_base"), base);
}

#[tokio::test]
async fn routed_leg_takes_second_pick() {
    let mut harness = Harness::new(settings(), deployment("group", "openai/first"));
    let mut second = deployment("backup", "openai/second");
    second.model_info.insert(String::from("id"), text("dep-2"));
    lock(&harness.routing.by_group).insert(String::from("backup"), second);
    lock(&harness.async_target.failures).insert(String::from("openai/first"));
    lock(&harness.prompts.managed).push(String::from("group"));
    *lock(&harness.prompts.leg) = PromptLeg::Routed;
    Arc::get_mut(&mut harness.router.parts).unwrap().fallbacks = Arc::new(BackupWalk);
    let answer = harness
        .router
        .acompletion(chat_request("group"), None, None)
        .await
        .unwrap();
    let first = Some(String::from("openai/first"));
    let then = Some(String::from("openai/second"));
    assert_eq!(called_models(&harness), vec![first, then]);
    assert_eq!(*lock(&harness.routing.selections), vec!["group", "backup"]);
    assert_eq!(*lock(&harness.stamps.stamped), vec!["group"]);
    // both attempts of the walk share the one handle the call began
    assert_eq!(*lock(&harness.compaction.begun), vec!["chat"]);
    let AsyncAnswer::Response(body) = answer else {
        panic!("the routed leg answers with the second deployment's response");
    };
    assert_eq!(hidden_param(&body, "model_id"), Some(text("dep-2")));
}
