use std::time::Duration;

use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use deadpool_postgres::Pool;
use indexmap::IndexMap;
use tokio_postgres::Row;

use super::super::SkillCalls;
use super::support::{
    arguments, caller_metadata, database, field, file_marker, logging_state, number, state_for,
    text, text_field,
};

fn hosted_form(user_id: &str, skill_id: Option<&str>) -> IndexMap<String, Json> {
    let metadata = caller_metadata(user_id);
    let mut entries = vec![
        ("custom_llm_provider", text("litellm_proxy")),
        ("metadata", metadata),
    ];
    if let Some(id) = skill_id {
        entries.push(("skill_id", text(id)));
    }
    arguments(&entries)
}

async fn create_hosted_skill(calls: &SkillCalls, log: &mut LoggingState) -> String {
    let metadata = caller_metadata("alice");
    let files = Json::List(vec![file_marker("skill.zip", Some("application/zip"))]);
    let args = arguments(&[
        ("custom_llm_provider", text("litellm_proxy")),
        ("display_title", text("Stored Skill")),
        ("description", text("Stored description")),
        ("instructions", text("Use the skill")),
        ("metadata", metadata),
        ("files", files),
        ("litellm_call_id", text("call-hosted")),
    ]);
    let created = calls
        .create(args, log, vec![b"stored-bytes".to_vec()])
        .await
        .expect("the hosted skill is created");
    assert_eq!(text_field(&created, "display_title"), "Stored Skill");
    assert_eq!(text_field(&created, "description"), "Stored description");
    text_field(&created, "id").to_owned()
}

async fn stored_row(client: &deadpool_postgres::Client, skill_id: &str) -> Row {
    client
        .query_one(
            "SELECT display_title, description, instructions, file_content, file_name, \
             file_type, created_by FROM \"LiteLLM_SkillsTable\" WHERE skill_id = $1",
            &[&skill_id],
        )
        .await
        .expect("the stored row")
}

fn assert_stored(row: &Row) {
    let title: Option<String> = row.get(0);
    let description: Option<String> = row.get(1);
    let instructions: Option<String> = row.get(2);
    let content: Option<Vec<u8>> = row.get(3);
    let file_name: Option<String> = row.get(4);
    let file_type: Option<String> = row.get(5);
    let owner: Option<String> = row.get(6);
    assert_eq!(title.as_deref(), Some("Stored Skill"));
    assert_eq!(description.as_deref(), Some("Stored description"));
    assert_eq!(instructions.as_deref(), Some("Use the skill"));
    assert_eq!(content.as_deref(), Some(b"stored-bytes".as_slice()));
    assert_eq!(file_name.as_deref(), Some("skill.zip"));
    assert_eq!(file_type.as_deref(), Some("application/zip"));
    assert_eq!(owner.as_deref(), Some("alice"));
}

async fn list_get_delete(calls: &SkillCalls, log: &mut LoggingState, skill_id: &str) {
    let mut list_entries = hosted_form("alice", None);
    list_entries.insert("limit".to_owned(), number(10));
    let listed = calls
        .list(list_entries, log)
        .await
        .expect("the hosted list");
    let Json::List(data) = field(&listed, "data") else {
        panic!("data is not a list");
    };
    assert_eq!(data.len(), 1);
    assert_eq!(text_field(&data[0], "id"), skill_id);

    let fetched = calls
        .get(hosted_form("alice", Some(skill_id)), log)
        .await
        .expect("the hosted skill");
    assert_eq!(text_field(&fetched, "id"), skill_id);
    assert_eq!(text_field(&fetched, "display_title"), "Stored Skill");

    let deleted = calls
        .delete(hosted_form("alice", Some(skill_id)), log)
        .await
        .expect("the hosted deletion");
    assert_eq!(text_field(&deleted, "id"), skill_id);
    assert_eq!(text_field(&deleted, "type"), "skill_deleted");
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn remaining_rows(pool: &Pool, skill_id: &str) -> i64 {
    let client = pool.get().await.expect("a database client");
    let row = client
        .query_one(
            "SELECT count(*) FROM \"LiteLLM_SkillsTable\" WHERE skill_id = $1",
            &[&skill_id],
        )
        .await
        .expect("the row count");
    row.get(0)
}

#[tokio::test]
async fn hosted_proxy_create_list_get_delete_use_the_skill_table_without_upstream() {
    let (fixture, pool) = database().await;
    let serving = serve(
        reply("200 OK", &[("content-type", "application/json")], "{}"),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let state = state_for(
        &format!("http://{}", serving.address),
        "config-key",
        Some(&fixture.options.url),
    );
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();

    let skill_id = create_hosted_skill(&calls, &mut log).await;
    {
        let client = pool.get().await.expect("a database client");
        let row = stored_row(&client, &skill_id).await;
        assert_stored(&row);
    }
    list_get_delete(&calls, &mut log, &skill_id).await;
    assert_eq!(remaining_rows(&pool, &skill_id).await, 0);

    drop(calls);
    drop(state);
    close(fixture, pool).await;
    assert!(matches!(serving.finish(), Err(FixtureError::NoRequest)));
}
