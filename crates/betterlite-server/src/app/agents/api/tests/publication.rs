use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    GroupAppend, PublicGroupConfigWriter as _, PublicGroupStore as _,
};
use futures_util::future::join;

use super::{Reload, database, names, reloading_state, writer_over};
use crate::app::agents::api::group_writer::settle_groups;
use crate::app::agents::api::public_groups::PublicAgentGroups;

fn appending(agent_id: &str) -> GroupAppend {
    GroupAppend {
        agent_id: agent_id.to_owned(),
        known_ids: BTreeSet::from([agent_id.to_owned()]),
    }
}

// two make_public calls at once on one proxy take turns, so the second appends to the list the first saved
#[tokio::test]
async fn two_single_agent_publications_at_once_keep_both_agents() {
    let (fixture, pool) = database().await;
    let nothing = Reload {
        yaml: "{}",
        general: "{}",
        stored: "{}",
    };
    let state = reloading_state(pool.clone(), nothing).await;
    let writer = writer_over(&state);
    let groups = PublicAgentGroups::default();
    let (one, two) = (appending("agent-1"), appending("agent-2"));
    let (first, second) = join(
        writer.append_public_group(&one, &groups),
        writer.append_public_group(&two, &groups),
    )
    .await;
    first.unwrap().unwrap();
    second.unwrap().unwrap();
    let mut listed = groups.groups().unwrap();
    listed.sort();
    assert_eq!(listed, names(&["agent-1", "agent-2"]));
    let live = state
        .settings
        .policy
        .store
        .state
        .config
        .lock()
        .await
        .snapshot();
    let saved: Vec<String> =
        serde_json::from_value(live["litellm_settings"]["public_agent_groups"].clone()).unwrap();
    assert_eq!(saved.len(), 2);
    let again = writer.append_public_group(&one, &groups).await.unwrap();
    assert_eq!(again, None);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

fn litellm_row(values: &[(&str, JsonValue)]) -> SettingsStore {
    let mut store = SettingsStore::from(Section::LitellmSettings);
    let row: BTreeMap<String, JsonValue> = values
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    store.apply_db_row(DbRow::from(Section::LitellmSettings), row);
    store
}

// the MCP save sets its list in the live settings while the agent save waits on the database, and both lists survive
#[test]
fn an_mcp_settings_save_during_the_database_save_keeps_both_lists() {
    let before = litellm_row(&[("drop_params", JsonValue::Bool(true))]);
    let saved = litellm_row(&[
        ("drop_params", JsonValue::Bool(true)),
        ("public_agent_groups", JsonValue::from(vec!["agent-1"])),
    ]);
    let mut live = before.clone();
    let mut published = live.resolved();
    published.insert(
        String::from("public_mcp_servers"),
        JsonValue::from(vec!["docs"]),
    );
    live.apply_runtime_values(published);
    settle_groups(&mut live, &before, saved.clone(), &names(&["agent-1"])).unwrap();
    assert_eq!(
        live.get("public_agent_groups"),
        Some(&JsonValue::from(vec!["agent-1"]))
    );
    assert_eq!(
        live.get("public_mcp_servers"),
        Some(&JsonValue::from(vec!["docs"]))
    );
    let mut untouched = before.clone();
    settle_groups(&mut untouched, &before, saved.clone(), &names(&["agent-1"])).unwrap();
    assert_eq!(untouched, saved);
}
