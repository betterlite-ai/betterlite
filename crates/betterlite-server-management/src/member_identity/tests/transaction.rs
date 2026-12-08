use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;

use crate::member_identity::process::{MemberWriteContext, process_team_members};
use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};

use super::postgres::Harness;
use super::support::writes::{BudgetRecord, FakeWrites, RecordingBudget, SessionWrites, WriteCall};
use super::support::{auth, member, settings, team};

pub(super) async fn same_transaction_and_budget_arguments() {
    let harness = Harness::open().await;
    let mut client = harness.pool.get().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let writes = SessionWrites {
        session: &transaction,
        inner: FakeWrites::default(),
    };
    let budget = RecordingBudget::resolving(Some("budget-x".to_owned()));
    let team_row = team_with_member_budget();
    let member_settings = settings();
    let context = MemberWriteContext {
        settings: &member_settings,
        params: None,
        tables: &writes,
        budget: &budget,
    };
    let caller = auth(&[("user_id", "admin-1"), ("user_role", "proxy_admin")]);
    let processed = process_team_members(
        &transaction_request(),
        &team_row,
        &caller,
        "proxy-admin",
        &context,
    )
    .await
    .unwrap();
    assert_eq!(processed.users.len(), 1);
    assert_eq!(budget.calls(), vec![expected_budget_record()]);
    assert!(writes.inner.calls().contains(&WriteCall::UpsertMembership {
        user_id: "u1".to_owned(),
        team_id: "team-1".to_owned(),
        budget_id: Some("budget-x".to_owned()),
    }));
    drop(writes);
    drop(transaction);
    drop(client);
    harness.close().await;
}

fn team_with_member_budget() -> LiteLLMTeamTable {
    let mut metadata = BTreeMap::new();
    metadata.insert(
        "team_member_budget_id".to_owned(),
        JsonData::String("budget-1".to_owned()),
    );
    team("team-1", &[], None, Some(&metadata))
}

fn transaction_request() -> TeamMemberAddRequest {
    TeamMemberAddRequest {
        member: OneOrMany::One(member(Some("u1"), None)),
        team_id: "team-1".to_owned(),
        max_budget_in_team: Some(Decimal::new(125, 1)),
        budget_duration: Some("1d".to_owned()),
        allowed_models: Some(vec!["gpt-4o".to_owned()]),
    }
}

fn expected_budget_record() -> BudgetRecord {
    BudgetRecord {
        max_budget_in_team: Some(Amount(Decimal::new(125, 1))),
        allowed_models: Some(vec!["gpt-4o".to_owned()]),
        budget_duration: Some("1d".to_owned()),
        default_team_budget_id: Some("budget-1".to_owned()),
        actor: "admin-1".to_owned(),
        has_session: true,
    }
}
