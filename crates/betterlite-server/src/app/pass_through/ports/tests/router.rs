use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_passthrough::passthrough_openai_routes::socket::ModelAllowlistPort as _;
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::super::router::AllowlistAdapter;
use crate::routes::tests::{empty_config, state_for};

fn texts(values: &[&str]) -> JsonData {
    JsonData::Array(
        values
            .iter()
            .map(|value| JsonData::String((*value).to_owned()))
            .collect(),
    )
}

fn key(models: &[&str], team_models: &[&str], team_id: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::from([
        ("models".to_owned(), texts(models)),
        ("team_models".to_owned(), texts(team_models)),
    ]);
    if let Some(team) = team_id {
        fields.insert("team_id".to_owned(), JsonData::String(team.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn lists(entries: &[&[&str]]) -> Vec<Vec<String>> {
    entries
        .iter()
        .map(|list| list.iter().map(|model| (*model).to_owned()).collect())
        .collect()
}

#[rstest]
#[case::key_and_team_lists(&["gpt-4o"], &["claude-3"], None, &[&["gpt-4o"], &["claude-3"]])]
#[case::all_team_models_without_a_team(&["all-team-models"], &["claude-3"], None, &[&[], &["claude-3"]])]
#[case::all_team_models_with_a_team(&["all-team-models"], &["claude-3"], Some("team-1"), &[&["claude-3"], &["claude-3"]])]
#[tokio::test]
async fn router_allowlists_without_a_database_are_the_key_and_team_lists(
    #[case] models: &[&str],
    #[case] team_models: &[&str],
    #[case] team_id: Option<&str>,
    #[case] expected: &[&[&str]],
) {
    let state = state_for(&empty_config());
    assert!(!state.model_grant_intersection.database);
    let adapter = AllowlistAdapter {
        state,
        tasks: TaskTracker::new(),
    };

    let allowlists = adapter
        .model_allowlists(&key(models, team_models, team_id))
        .await
        .unwrap();

    assert_eq!(allowlists, lists(expected));
}
