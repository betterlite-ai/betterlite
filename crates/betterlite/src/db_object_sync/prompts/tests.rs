#![cfg(test)]

use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRowJson;

use super::load_prompts;
use crate::config_boot::test_support::capture_logs;
use crate::db_object_sync::tests::support::{
    fixture, general_settings, prompt_row, prompt_spec, row_with_params,
};

#[tokio::test]
async fn a_loaded_row_registers_the_prompt_and_its_callback() {
    let fixture = fixture(&general_settings("{}"));
    fixture
        .store
        .seed_prompts(vec![prompt_row("greeting", 1, "development", "dotprompt")]);
    load_prompts(&fixture.sync, &fixture.store).await;
    assert_eq!(
        fixture.registry_keys().await,
        vec![String::from("greeting.v1::development")]
    );
    assert_eq!(fixture.callbacks.calls(), vec![String::from("add")]);
    assert_eq!(fixture.calls(), vec!["prompts"]);
}

#[tokio::test]
async fn a_deleted_database_prompt_leaves_the_registry_and_a_config_prompt_stays() {
    let fixture = fixture(&general_settings("{}"));
    fixture
        .seed_prompt_spec(prompt_spec("gone.v1", "development", "db"))
        .await;
    fixture
        .seed_prompt_spec(prompt_spec("keeper.v1", "development", "config"))
        .await;
    load_prompts(&fixture.sync, &fixture.store).await;
    assert_eq!(
        fixture.registry_keys().await,
        vec![String::from("keeper.v1::development")]
    );
    assert_eq!(fixture.callbacks.calls(), vec![String::from("remove")]);
}

#[tokio::test]
async fn an_unparsable_row_keeps_the_deleted_prompt_in_the_registry() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture
        .seed_prompt_spec(prompt_spec("stale.v1", "development", "db"))
        .await;
    fixture.store.seed_prompts(vec![
        prompt_row("fresh", 1, "development", "dotprompt"),
        row_with_params(
            "broken",
            1,
            "development",
            PromptRowJson::Text(String::from("{not json")),
        ),
    ]);
    load_prompts(&fixture.sync, &fixture.store).await;
    let keys = fixture.registry_keys().await;
    assert!(keys.contains(&String::from("stale.v1::development")));
    assert!(keys.contains(&String::from("fresh.v1::development")));
    assert!(!fixture.callbacks.calls().contains(&String::from("remove")));
    assert!(
        logs.contents()
            .contains("failed to parse prompt row broken:")
    );
}

#[tokio::test]
async fn a_failing_prompt_sync_is_logged_and_the_rest_still_sync() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.seed_prompts(vec![
        prompt_row("good", 1, "development", "dotprompt"),
        prompt_row("bad", 1, "development", "no_such_integration"),
    ]);
    load_prompts(&fixture.sync, &fixture.store).await;
    let keys = fixture.registry_keys().await;
    assert!(keys.contains(&String::from("good.v1::development")));
    assert!(!keys.contains(&String::from("bad.v1::development")));
    assert!(logs.contents().contains("failed to sync prompt bad.v1:"));
}

#[tokio::test]
async fn a_failing_prompt_read_leaves_the_registry_alone() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture
        .seed_prompt_spec(prompt_spec("stale.v1", "development", "db"))
        .await;
    fixture.store.fail("prompts");
    load_prompts(&fixture.sync, &fixture.store).await;
    assert_eq!(
        fixture.registry_keys().await,
        vec![String::from("stale.v1::development")]
    );
    assert!(fixture.callbacks.calls().is_empty());
    assert!(
        logs.contents()
            .contains("ProxyConfig:_init_prompts_in_db - prompts failed")
    );
}
