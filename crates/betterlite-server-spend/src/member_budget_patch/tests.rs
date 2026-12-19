#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;

use crate::member_budget_patch::clone::clone_default_budget;
use crate::member_budget_patch::entity::EntityBudgetData;
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::patch::{
    BudgetLimitValue as _, MemberBudgetPatchSource, PrismaValue, has_meaningful_budget_limit,
    member_budget_patch, prisma_value,
};
use crate::member_budget_patch::ports::BudgetWriteTx;
use crate::member_budget_patch::resolve::{NewMemberBudgetRequest, resolve_member_budget_id};
use crate::member_budget_patch::upsert::upsert_budget_and_membership;

mod postgres;
mod support;

use support::{
    Event, FakeBudget, RESET_1H, TestClock, amount, handle_entity, json, member_target, patch,
    record, shared_ids, source, values,
};

#[tokio::test]
async fn empty_patch_no_reads() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("budget"), Some("budget"), &shared);
    upsert_budget_and_membership(&fake, &target, "member", &patch("{}"), &reset_clock.clock())
        .await
        .unwrap();
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn duration_reset_before_read() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    // A day count beyond u64 fails the reset computation, which runs before the first database access.
    let data = patch(r#"{"budget_duration":"99999999999999999999d"}"#);
    let error = upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap_err();
    assert!(matches!(error, MemberBudgetError::Reset(_)));
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn private_update_actor() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"private","max_budget":10.0,"tpm_limit":3}"#,
    ));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("private"), None, &shared);
    let first = patch(r#"{"max_budget":20.0}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &first, &reset_clock.clock())
        .await
        .unwrap();
    let second = patch(r#"{"rpm_limit":1}"#);
    upsert_budget_and_membership(&fake, &target, "", &second, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("private")),
            Event::Update(String::from("private")),
            Event::Find(String::from("private")),
            Event::Update(String::from("private")),
        ]
    );
    let updates = fake.updates();
    assert_eq!(updates[0].0, "private");
    assert_eq!(updates[0].1.get("max_budget"), Some(&json("20.0")));
    assert_eq!(updates[0].1.get("tpm_limit"), None);
    assert_eq!(
        updates[0].1.get("updated_by"),
        Some(&JsonData::String(String::from("member-user")))
    );
    assert_eq!(
        updates[1].1.get("updated_by"),
        Some(&JsonData::String(String::new()))
    );
}

#[tokio::test]
async fn missing_private_update_fails() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("gone"), None, &shared);
    let data = patch(r#"{"tpm_limit":5}"#);
    let error = upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap_err();
    assert!(matches!(error, MemberBudgetError::MissingRow));
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("gone")),
            Event::Update(String::from("gone")),
        ]
    );
    assert!(fake.created().is_empty());
}

#[tokio::test]
async fn disconnect_keeps_budget() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(r#"{"budget_id":"private","tpm_limit":5}"#));
    fake.seed_membership(Some("private"));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("private"), None, &shared);
    let data = patch(r#"{"tpm_limit":null}"#);
    upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![Event::Find(String::from("private")), Event::Disconnect,]
    );
    assert!(fake.budget("private").is_some());
    assert_eq!(fake.membership(), None);
}

// The transaction's disconnect clears a link that exists; a member with no row fails the patch.
#[tokio::test]
async fn disconnect_without_membership_fails() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(r#"{"budget_id":"private","tpm_limit":5}"#));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("private"), None, &shared);
    let data = patch(r#"{"tpm_limit":null}"#);
    let error = upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap_err();
    assert!(matches!(error, MemberBudgetError::MissingRow));
    assert_eq!(
        fake.events(),
        vec![Event::Find(String::from("private")), Event::Disconnect,]
    );
    assert!(fake.budget("private").is_some());
}

#[tokio::test]
async fn shared_row_never_updated() {
    let fake = FakeBudget::new();
    let default = record(r#"{"budget_id":"team-default","max_budget":10.0}"#);
    fake.seed_budget(default.clone());
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"max_budget":30.0}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("team-default")),
            Event::Create,
            Event::Connect(String::from("created-budget")),
        ]
    );
    assert!(fake.updates().is_empty());
    assert_eq!(fake.budget("team-default"), Some(default));
    assert_eq!(fake.created()[0].get("max_budget"), Some(&json("30.0")));
    assert_eq!(fake.membership(), Some(String::from("created-budget")));
}

#[tokio::test]
async fn shared_id_set_clone() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(r#"{"budget_id":"shared","tpm_limit":2}"#));
    let shared = shared_ids(&["shared"]);
    let reset_clock = TestClock::new();
    let target = member_target(Some("shared"), None, &shared);
    let data = patch(r#"{"rpm_limit":9}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("shared")),
            Event::Create,
            Event::Connect(String::from("created-budget")),
        ]
    );
    assert!(fake.updates().is_empty());
    assert_eq!(fake.created()[0].get("rpm_limit"), Some(&json("9")));
    assert_eq!(fake.created()[0].get("tpm_limit"), Some(&json("2")));
}

#[tokio::test]
async fn temp_only_skips_source() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(r#"{"budget_id":"team-default","max_budget":10.0}"#));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"temp_budget_increase":5.0,"temp_budget_expiry":"2026-03-01T12:00:00Z"}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![
            Event::Create,
            Event::Connect(String::from("created-budget"))
        ]
    );
    let created = &fake.created()[0];
    assert!(!created.contains_key("max_budget"));
    assert!(!created.contains_key("budget_reset_at"));
    assert_eq!(created.get("temp_budget_increase"), Some(&json("5.0")));
}

#[tokio::test]
async fn temp_clear_keeps_shared_link() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(r#"{"budget_id":"team-default","max_budget":10.0}"#));
    fake.seed_membership(Some("team-default"));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"temp_budget_increase":null,"temp_budget_expiry":null}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert!(fake.events().is_empty());
    assert!(fake.created().is_empty());
    assert_eq!(fake.membership(), Some(String::from("team-default")));
}

#[tokio::test]
async fn patch_carries_reset_window() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"team-default","max_budget":10.0,"budget_reset_at":"2030-06-01T00:00:00Z"}"#,
    ));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"tpm_limit":7}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    let created = &fake.created()[0];
    assert_eq!(created.get("max_budget"), Some(&json("10.0")));
    assert_eq!(created.get("tpm_limit"), Some(&json("7")));
    assert_eq!(
        created.get("budget_reset_at"),
        Some(&JsonData::String(String::from("2030-06-01T00:00:00Z")))
    );
}

#[tokio::test]
async fn duration_clear_omits_create_reset() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"team-default","max_budget":10.0,"budget_duration":"1d","budget_reset_at":"2030-06-01T00:00:00Z"}"#,
    ));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"budget_duration":null}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    let created = &fake.created()[0];
    assert_eq!(created.get("budget_duration"), Some(&JsonData::Null));
    assert!(!created.contains_key("budget_reset_at"));
    assert_eq!(created.get("max_budget"), Some(&json("10.0")));
}

#[tokio::test]
async fn create_then_membership_upsert() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(None, None, &shared);
    let data = patch(r#"{"max_budget":5.0}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![
            Event::Create,
            Event::Connect(String::from("created-budget"))
        ]
    );
    assert_eq!(fake.membership(), Some(String::from("created-budget")));
    let created = &fake.created()[0];
    assert_eq!(created.get("max_budget"), Some(&json("5.0")));
    assert_eq!(
        created.get("created_by"),
        Some(&JsonData::String(String::from("member-user")))
    );
}

#[tokio::test]
async fn explicit_empty_models_creates() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let models: Vec<String> = Vec::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: Some(&models),
        budget_duration: None,
        default_team_budget_id: None,
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, Some(String::from("created-budget")));
    let created = &fake.created()[0];
    assert_eq!(
        created.get("allowed_models"),
        Some(&JsonData::Array(Vec::new()))
    );
    assert_eq!(fake.events(), vec![Event::Create]);
}

#[tokio::test]
async fn missing_default_returns_none() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: Some("team-default"),
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, None);
    assert_eq!(
        fake.events(),
        vec![Event::Find(String::from("team-default"))]
    );
}

#[tokio::test]
async fn nothing_to_resolve_returns_none() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: None,
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, None);
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn session_table_wins() {
    let repository = FakeBudget::new();
    let session = FakeBudget::new();
    let session_ref: &dyn BudgetWriteTx = &session;
    let reset_clock = TestClock::new();
    let models = vec![String::from("gpt-4o")];
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: Some(&models),
        budget_duration: None,
        default_team_budget_id: None,
    };
    let id = resolve_member_budget_id(
        &repository,
        Some(session_ref),
        &request,
        "member",
        &reset_clock.clock(),
    )
    .await
    .unwrap();
    assert_eq!(id, Some(String::from("created-budget")));
    assert_eq!(session.events(), vec![Event::Create]);
    assert!(repository.events().is_empty());
}

#[tokio::test]
async fn default_budget_is_shared() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(r#"{"budget_id":"team-default","max_budget":10.0}"#));
    let reset_clock = TestClock::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: Some("team-default"),
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, Some(String::from("team-default")));
    assert!(fake.created().is_empty());
}

#[tokio::test]
async fn duration_without_default_creates_window() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: Some("1h"),
        default_team_budget_id: None,
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member-user", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, Some(String::from("created-budget")));
    let created = &fake.created()[0];
    assert_eq!(created.get("budget_duration"), Some(&json("\"1h\"")));
    assert_eq!(
        created.get("budget_reset_at"),
        Some(&json("\"2030-01-01T01:00:00Z\""))
    );
    assert_eq!(
        created.get("created_by"),
        Some(&JsonData::String(String::from("member-user")))
    );
}

#[tokio::test]
async fn missing_default_with_duration_returns_none() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: Some("1h"),
        default_team_budget_id: Some("team-default"),
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, None);
    assert!(fake.created().is_empty());
}

#[tokio::test]
async fn default_with_duration_clones() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(r#"{"budget_id":"team-default","max_budget":10.0}"#));
    let reset_clock = TestClock::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: Some("1h"),
        default_team_budget_id: Some("team-default"),
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member-user", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, Some(String::from("created-budget")));
    let created = &fake.created()[0];
    assert_eq!(created.get("max_budget"), Some(&json("10.0")));
    assert_eq!(
        created.get("budget_reset_at"),
        Some(&JsonData::String(String::from(RESET_1H)))
    );
}

#[tokio::test]
async fn zero_amount_creates() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let request = NewMemberBudgetRequest {
        max_budget_in_team: Some(amount("0")),
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: Some("team-default"),
    };
    let id = resolve_member_budget_id(&fake, None, &request, "member", &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(id, Some(String::from("created-budget")));
    assert_eq!(fake.created()[0].get("max_budget"), Some(&json("0.0")));
    assert_eq!(fake.events(), vec![Event::Create]);
}

#[tokio::test]
async fn clone_restarts_window() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"team-default","max_budget":10.0,"budget_duration":"1h","budget_reset_at":"2030-06-01T00:00:00Z"}"#,
    ));
    let reset_clock = TestClock::new();
    let id = clone_default_budget(
        &fake,
        "team-default",
        "member-user",
        Some("1h"),
        &reset_clock.clock(),
    )
    .await
    .unwrap();
    assert_eq!(id, Some(String::from("created-budget")));
    let created = &fake.created()[0];
    assert_eq!(created.get("budget_duration"), Some(&json("\"1h\"")));
    assert_eq!(
        created.get("budget_reset_at"),
        Some(&JsonData::String(String::from(RESET_1H)))
    );
    assert_eq!(created.get("max_budget"), Some(&json("10.0")));
}

#[tokio::test]
async fn clone_skips_empty_lists() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"team-default","allowed_models":[],"max_budget":0,"model_max_budget":{}}"#,
    ));
    let reset_clock = TestClock::new();
    let id = clone_default_budget(
        &fake,
        "team-default",
        "member-user",
        None,
        &reset_clock.clock(),
    )
    .await
    .unwrap();
    assert_eq!(id, Some(String::from("created-budget")));
    let created = &fake.created()[0];
    assert!(!created.contains_key("allowed_models"));
    assert!(!created.contains_key("budget_reset_at"));
    assert_eq!(created.get("max_budget"), Some(&json("0.0")));
    assert_eq!(
        created.get("model_max_budget"),
        Some(&JsonData::Object(BTreeMap::new()))
    );
}

#[tokio::test]
async fn clone_missing_default_returns_none() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let id = clone_default_budget(
        &fake,
        "team-default",
        "member-user",
        None,
        &reset_clock.clock(),
    )
    .await
    .unwrap();
    assert_eq!(id, None);
    assert!(fake.created().is_empty());
}

#[tokio::test]
async fn explicit_entity_budget_wins() {
    let data = EntityBudgetData::from_model(values(
        r#"{"budget_id":"explicit-budget","max_budget":5.0}"#,
    ));
    let created = handle_entity(&data, None, false, Some("admin-user")).await;
    assert_eq!(created.budget_id, Some(String::from("explicit-budget")));
    assert!(created.events.is_empty());
    let update =
        EntityBudgetData::from_model(values(r#"{"budget_id":"new-budget","max_budget":5.0}"#));
    let updated = handle_entity(&update, Some("old-budget"), false, Some("admin-user")).await;
    assert_eq!(updated.budget_id, Some(String::from("new-budget")));
    assert_eq!(updated.updates[0].0, "old-budget");
    assert!(updated.created.is_empty());
}

#[tokio::test]
async fn entity_direct_create_skips_route_guards() {
    let data = EntityBudgetData::from_mapping(values(r#"{"max_budget":-5.0}"#));
    let outcome = handle_entity(&data, None, false, Some("admin-user")).await;
    assert_eq!(outcome.budget_id, Some(String::from("created-budget")));
    let created = &outcome.created[0];
    assert_eq!(created.get("max_budget"), Some(&json("-5.0")));
    assert_eq!(
        created.get("created_by"),
        Some(&JsonData::String(String::from("admin-user")))
    );
}

#[tokio::test]
async fn entity_update_old_before_relink() {
    let data =
        EntityBudgetData::from_model(values(r#"{"budget_id":"new-budget","max_budget":7.5}"#));
    let outcome = handle_entity(&data, Some("old-budget"), false, Some("admin-user")).await;
    assert_eq!(outcome.budget_id, Some(String::from("new-budget")));
    assert_eq!(outcome.updates.len(), 1);
    let (budget_id, update) = &outcome.updates[0];
    assert_eq!(budget_id, "old-budget");
    assert_eq!(update.get("budget_id"), Some(&json("\"old-budget\"")));
    assert_eq!(update.get("max_budget"), Some(&json("7.5")));
    assert_eq!(
        update.get("updated_by"),
        Some(&JsonData::String(String::from("admin-user")))
    );
    assert!(!update.contains_key("budget_duration"));
    assert!(!update.contains_key("budget_reset_at"));
    assert!(outcome.events.is_empty());
}

#[tokio::test]
async fn entity_update_without_budget_fields_keeps_old_id() {
    let data = EntityBudgetData::from_model(values("{}"));
    let outcome = handle_entity(&data, Some("old-budget"), false, Some("admin-user")).await;
    assert_eq!(outcome.budget_id, Some(String::from("old-budget")));
    assert!(outcome.updates.is_empty());
    assert!(outcome.events.is_empty());
}

#[tokio::test]
async fn entity_update_drops_fields_budget_new_request_lacks() {
    let data = EntityBudgetData::from_model(values(
        r#"{"budget_id":"old-budget","max_budget":5.0,"allowed_models":["gpt-4o"],"temp_budget_increase":2.0}"#,
    ));
    let outcome = handle_entity(&data, Some("old-budget"), false, Some("admin-user")).await;
    assert_eq!(outcome.budget_id, Some(String::from("old-budget")));
    let update = &outcome.updates[0].1;
    assert_eq!(update.get("max_budget"), Some(&json("5")));
    assert!(!update.contains_key("allowed_models"));
    assert!(!update.contains_key("temp_budget_increase"));
}

#[tokio::test]
async fn entity_keeps_only_budget_fields() {
    let model = EntityBudgetData::from_model(values(
        r#"{"max_budget":5.0,"soft_budget":null,"unknown":1}"#,
    ));
    assert!(!model.fields.contains_key("unknown"));
    assert!(!model.fields.contains_key("soft_budget"));
    assert_eq!(model.fields.get("max_budget"), Some(&json("5.0")));
    let mapping = EntityBudgetData::from_mapping(values(r#"{"max_budget":null,"unknown":1}"#));
    assert!(!mapping.fields.contains_key("unknown"));
    assert_eq!(mapping.fields.get("max_budget"), Some(&JsonData::Null));
}

#[tokio::test]
async fn duration_cleared_only_for_existing() {
    let data = EntityBudgetData::from_model(values(r#"{"max_budget":5.0}"#));
    let created = handle_entity(&data, None, true, Some("admin-user")).await;
    assert!(!created.created[0].contains_key("budget_duration"));
    let updated = handle_entity(&data, Some("old-budget"), true, Some("admin-user")).await;
    let update = &updated.updates[0].1;
    assert_eq!(update.get("budget_duration"), Some(&JsonData::Null));
    assert_eq!(update.get("budget_reset_at"), Some(&JsonData::Null));
}

#[tokio::test]
async fn duration_cleared_without_existing_writes_nothing() {
    let data = EntityBudgetData::from_model(values("{}"));
    let outcome = handle_entity(&data, None, true, Some("admin-user")).await;
    assert_eq!(outcome.budget_id, None);
    assert!(outcome.created.is_empty());
}

#[tokio::test]
async fn entity_empty_data_returns_none() {
    let data = EntityBudgetData::from_model(values("{}"));
    let outcome = handle_entity(&data, None, false, Some("admin-user")).await;
    assert_eq!(outcome.budget_id, None);
    assert!(outcome.created.is_empty());
    assert!(outcome.events.is_empty());
}

#[tokio::test]
async fn mapping_null_creates_audit_only_row() {
    let data = EntityBudgetData::from_mapping(values(r#"{"max_budget":null}"#));
    let outcome = handle_entity(&data, None, false, Some("admin-user")).await;
    assert_eq!(outcome.created.len(), 1);
    let created = &outcome.created[0];
    assert!(!created.contains_key("max_budget"));
    assert_eq!(
        created.get("created_by"),
        Some(&JsonData::String(String::from("admin-user")))
    );
}

#[tokio::test]
async fn absent_keeps() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"private","max_budget":10.0,"tpm_limit":3}"#,
    ));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("private"), None, &shared);
    let data = patch(r#"{"max_budget":11.0}"#);
    upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap();
    let update = &fake.updates()[0].1;
    assert_eq!(update.get("max_budget"), Some(&json("11.0")));
    assert!(!update.contains_key("tpm_limit"));
}

#[tokio::test]
async fn null_clears() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"private","max_budget":10.0,"tpm_limit":3}"#,
    ));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("private"), None, &shared);
    let data = patch(r#"{"max_budget":null}"#);
    upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("private")),
            Event::Update(String::from("private")),
        ]
    );
    assert_eq!(fake.updates()[0].1.get("max_budget"), Some(&JsonData::Null));
}

#[tokio::test]
async fn shared_default_clone() {
    let fake = FakeBudget::new();
    let default = record(r#"{"budget_id":"team-default","max_budget":10.0,"soft_budget":2.0}"#);
    fake.seed_budget(default.clone());
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"rpm_limit":4}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    let created = &fake.created()[0];
    assert_eq!(created.get("rpm_limit"), Some(&json("4")));
    assert_eq!(created.get("soft_budget"), Some(&json("2.0")));
    assert_eq!(fake.budget("team-default"), Some(default));
}

#[tokio::test]
async fn temporary_only_inherits() {
    let fake = FakeBudget::new();
    let default = record(r#"{"budget_id":"team-default","max_budget":10.0}"#);
    fake.seed_budget(default.clone());
    fake.seed_membership(Some("team-default"));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"temp_budget_increase":5.0,"temp_budget_expiry":"2026-03-01T12:00:00Z"}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert!(!fake.created()[0].contains_key("max_budget"));
    assert_eq!(fake.budget("team-default"), Some(default));
    assert_eq!(fake.membership(), Some(String::from("created-budget")));
}

#[tokio::test]
async fn patch_copies_source_allowances() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"team-default","max_budget":10.0,"budget_duration":"1d","allowed_models":["gpt-4o"]}"#,
    ));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"tpm_limit":7}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    let created = &fake.created()[0];
    assert_eq!(created.get("budget_duration"), Some(&json("\"1d\"")));
    assert_eq!(created.get("allowed_models"), Some(&json(r#"["gpt-4o"]"#)));
}

#[tokio::test]
async fn carried_window() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"team-default","max_budget":10.0,"budget_reset_at":"2030-06-01T00:00:00Z"}"#,
    ));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"max_budget":12.0}"#);
    upsert_budget_and_membership(&fake, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.created()[0].get("budget_reset_at"),
        Some(&JsonData::String(String::from("2030-06-01T00:00:00Z")))
    );
}

#[tokio::test]
async fn no_limits_disconnect() {
    let fake = FakeBudget::new();
    fake.seed_budget(record(
        r#"{"budget_id":"private","tpm_limit":3,"allowed_models":["gpt-4o"]}"#,
    ));
    fake.seed_membership(Some("private"));
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("private"), None, &shared);
    let data = patch(r#"{"tpm_limit":null,"allowed_models":[]}"#);
    upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert_eq!(
        fake.events(),
        vec![Event::Find(String::from("private")), Event::Disconnect,]
    );
    assert!(fake.budget("private").is_some());
}

#[tokio::test]
async fn no_meaningful_limit_without_membership_writes_nothing() {
    let fake = FakeBudget::new();
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(None, None, &shared);
    let data = patch(r#"{"allowed_models":[]}"#);
    upsert_budget_and_membership(&fake, &target, "member", &data, &reset_clock.clock())
        .await
        .unwrap();
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn patch_keeps_only_supplied_columns() {
    let parsed = source(r#"{"max_budget_in_team":12.5,"tpm_limit":null,"unknown":1}"#);
    let mapped = member_budget_patch(&parsed);
    assert_eq!(mapped.len(), 2);
    assert_eq!(mapped.get("max_budget"), Some(&json("12.5")));
    assert_eq!(mapped.get("tpm_limit"), Some(&JsonData::Null));
    assert!(!mapped.contains_key("unknown"));
}

#[tokio::test]
async fn only_none_and_empty_list_are_unset() {
    assert!(!JsonData::Null.is_set_budget_value());
    assert!(!JsonData::Array(Vec::new()).is_set_budget_value());
    assert!(json("0").is_set_budget_value());
    assert!(JsonData::Bool(false).is_set_budget_value());
    assert!(json("\"\"").is_set_budget_value());
    assert!(json("{}").is_set_budget_value());
    assert!(PrismaValue::Tuple { items: Vec::new() }.is_set_budget_value());
    assert!(!PrismaValue::List { items: Vec::new() }.is_set_budget_value());
}

#[tokio::test]
async fn meaningful_limit_uses_the_registry() {
    let mut supplied = values(
        r#"{"budget_id":"row","tpd_limit":5,"allowed_models":[],"temp_budget_expiry":"2026-03-01T12:00:00Z"}"#,
    );
    assert!(has_meaningful_budget_limit(&supplied));
    supplied.remove("temp_budget_expiry");
    assert!(!has_meaningful_budget_limit(&supplied));
}

#[tokio::test]
async fn prisma_value_converts_only_the_top_tuple() {
    let inner = PrismaValue::Tuple {
        items: vec![PrismaValue::Scalar { value: json("1") }],
    };
    let input = PrismaValue::Tuple {
        items: vec![inner, PrismaValue::List { items: Vec::new() }],
    };
    let PrismaValue::List { items } = prisma_value(input) else {
        panic!("a top-level tuple becomes a list");
    };
    assert!(matches!(items.first(), Some(PrismaValue::Tuple { .. })));
    assert!(matches!(items.get(1), Some(PrismaValue::List { .. })));
}

#[tokio::test]
async fn field_decode_error_names_the_field() {
    let error =
        MemberBudgetPatchSource::from_provided(&values(r#"{"tpm_limit":"many"}"#)).unwrap_err();
    let MemberBudgetError::Field { field, .. } = error else {
        panic!("a malformed field is a field error");
    };
    assert_eq!(field, "tpm_limit");
}

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres::failure_effects().await;
}
