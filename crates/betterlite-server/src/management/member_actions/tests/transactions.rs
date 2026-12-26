use super::super::transaction::Transactions;
use super::{database::setup, request};
use axum::http::StatusCode;
use betterlite_server_management::team_member_budgets::ports::MemberBudgetTransactions as _;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[tokio::test]
async fn dropped_transactions_leave_the_pool() {
    let (fixture, state, store) = setup().await;
    let transactions = Transactions {
        store: Arc::clone(&store),
        reset: state.config.sections.budget_reset.clone(),
    };
    let mut transaction = transactions.begin().await.unwrap();
    assert_eq!(
        transaction
            .memberships("team", &["first".to_owned()])
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        transaction
            .shared_budget_ids(&BTreeSet::from(["shared".to_owned()]))
            .await
            .unwrap(),
        BTreeSet::from(["shared".to_owned()])
    );
    assert_eq!(transaction.find_budget("absent").await.unwrap(), None);
    transaction.commit().await.unwrap();
    assert!(transaction.commit().await.is_err());
    let abandoned = transactions.begin().await.unwrap();
    let size = store.pool.as_ref().unwrap().status().size;
    drop(abandoned);
    assert_eq!(
        store.pool.as_ref().unwrap().status().size.checked_add(1),
        Some(size)
    );
    drop(transaction);
    drop(transactions);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn cross_team_sharing_and_private_edits() {
    let (fixture, state, store) = setup().await;
    let client = store.session().await.unwrap();
    client.batch_execute(r#"UPDATE "LiteLLM_TeamTable" SET metadata='{}' WHERE team_id='team'; INSERT INTO "LiteLLM_TeamTable" (team_id) VALUES ('other'); UPDATE "LiteLLM_TeamMembership" SET team_id='other' WHERE user_id='second';"#).await.unwrap();
    let (status, body) = request(&state, "bulk_update", r#"{"members":[{"user_id":"first","rpm_limit":20,"budget_duration":"7d","allowed_models":["new","ordered"]}]}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = client.query_one(r#"SELECT budget_id FROM "LiteLLM_TeamMembership" WHERE team_id='team' AND user_id='first'"#, &[]).await.unwrap().get::<_, String>(0);
    assert_ne!(first, "shared");
    let (edited_status, edited_body) = request(
        &state,
        "bulk_update",
        r#"{"members":[{"user_id":"first","rpm_limit":0,"budget_duration":null}]}"#,
    )
    .await;
    assert_eq!(edited_status, StatusCode::OK, "{edited_body}");
    let row = client.query_one(r#"SELECT budget_id,rpm_limit,budget_reset_at::text,allowed_models FROM "LiteLLM_BudgetTable" WHERE budget_id=$1"#, &[&first]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), first);
    assert_eq!(row.get::<_, i64>(1), 0);
    assert_eq!(row.get::<_, Option<String>>(2), None);
    assert_eq!(row.get::<_, Vec<String>>(3), ["new", "ordered"]);
    let rows = client
        .query(
            r#"SELECT budget_id,rpm_limit FROM "LiteLLM_BudgetTable""#,
            &[],
        )
        .await
        .unwrap();
    let rates: BTreeMap<String, i64> = rows
        .iter()
        .map(|entry| (entry.get(0), entry.get(1)))
        .collect();
    assert_eq!(rates.get("shared"), Some(&10));
    drop(client);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}
