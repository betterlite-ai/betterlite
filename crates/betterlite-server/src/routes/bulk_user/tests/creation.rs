use std::sync::Arc;

use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::master_key_context;
use betterlite_server_management::user_contracts::bulk_new::BulkNewUserResponse;
use secrecy::SecretString;
use tokio_postgres::Client;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{application, database};
use crate::routes::bulk_user::routes;
use crate::state::ServerState;

const USERS: &str = r#"{"users":[
    {"user_id":"existing"},
    {"user_id":"email-conflict","user_email":"KNOWN@example.com"},
    {"user_id":"created","auto_create_key":true,"metadata":{"note":"kept"},"teams":[{"team_id":"team","max_budget_in_team":12}],"organizations":["org"]},
    {"user_id":"no-key","teams":["default-team"]},
    {"teams":["missing-team"]}
]}"#;

#[tokio::test]
async fn production_bulk_create() {
    let (fixture, client, connections) = database().await;
    seed(&client).await;
    let state = application(&fixture);
    let response = create(&state, USERS).await;
    verify_response(&response);
    verify_rows(&client).await;
    verify_audit(&client).await;
    drop(client);
    drop(connections);
    fixture.close_async().await.unwrap();
}

async fn seed(client: &Client) {
    client.batch_execute(r#"
        INSERT INTO "LiteLLM_UserTable" (user_id,user_email) VALUES ('existing','known@example.com'),('other','other@example.com');
        INSERT INTO "LiteLLM_BudgetTable" (budget_id,created_by,updated_by) VALUES ('default-budget','master','master');
        INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,created_by,updated_by) VALUES ('org','Org','default-budget','master','master');
        INSERT INTO "LiteLLM_TeamTable" (team_id,members_with_roles,metadata) VALUES ('team','[]','{}'),('default-team','[]','{"team_member_budget_id":"default-budget"}');
    "#).await.unwrap();
}

async fn create(state: &Arc<ServerState>, payload: &str) -> BulkNewUserResponse {
    let master = SecretString::from("master");
    let caller = master_key_context(Some(&master), &master).unwrap().unwrap();
    let tasks = TaskTracker::new();
    let response = routes(state)
        .layer(Extension(caller))
        .layer(Extension(tasks.clone()))
        .oneshot(
            Request::post("/management/v1/users/bulk")
                .body(Body::from(payload.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    tasks.close();
    tasks.wait().await;
    serde_json::from_str(&body).unwrap()
}

async fn verify_rows(client: &Client) {
    // The bulk insert stores JSON columns as serialized text, the way Prisma stores a str.
    let created = client.query_one(r#"SELECT (metadata #>> '{}')::jsonb ->> 'note' FROM "LiteLLM_UserTable" WHERE user_id='created'"#, &[]).await.unwrap();
    assert_eq!(created.get::<_, String>(0), "kept");
    let key = client
        .query_one(
            r#"SELECT user_id FROM "LiteLLM_VerificationToken" WHERE user_id='created'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(key.get::<_, String>(0), "created");
    // The organization follow-up fails before writing the membership; see verify_response.
    let memberships = client
        .query(
            r#"SELECT user_id FROM "LiteLLM_OrganizationMembership" WHERE organization_id='org'"#,
            &[],
        )
        .await
        .unwrap();
    assert!(memberships.is_empty());
    let budget = client.query_one(r#"SELECT b.max_budget FROM "LiteLLM_TeamMembership" m JOIN "LiteLLM_BudgetTable" b ON m.budget_id=b.budget_id WHERE m.user_id='created'"#, &[]).await.unwrap();
    assert_eq!(budget.get::<_, f64>(0).to_bits(), 12.0_f64.to_bits());
    let shared = client
        .query_one(
            r#"SELECT budget_id FROM "LiteLLM_TeamMembership" WHERE user_id='no-key'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(shared.get::<_, String>(0), "default-budget");
}

async fn verify_audit(client: &Client) {
    let row = client.query_one(r#"SELECT updated_values #>> '{}' FROM "LiteLLM_AuditLog" WHERE object_id='created' AND action='created'"#, &[]).await.unwrap();
    let text: String = row.get(0);
    let fields: JsonData = serde_json::from_str(&text).unwrap();
    let rendered = serde_json::to_string(&fields).unwrap();
    assert!(rendered.contains("created"));
    assert!(!rendered.contains(":null"));
}

fn verify_response(response: &BulkNewUserResponse) {
    assert_eq!(response.meta.total_requested, 5);
    assert_eq!(response.meta.created, 2);
    assert_eq!(response.meta.failed, 3);
    let id_failure = response.data.first().unwrap().error.as_deref().unwrap();
    assert!(id_failure.contains("already exists"));
    let email_failure = response.data[1].error.as_deref().unwrap();
    assert!(email_failure.contains("already exists"));
    let created = &response.data[2];
    assert!(created.success);
    assert_eq!(created.teams.as_ref().unwrap(), &["team"]);
    assert!(created.key.is_some());
    // LiteLLM's Prisma fields.Json parses the row's JSON-string columns; B828's reader rejects them.
    let organization_failure = created
        .error
        .as_deref()
        .expect("the organization follow-up should report its failure");
    assert!(
        organization_failure.starts_with("Failed to add user to organizations: "),
        "{organization_failure}"
    );
    assert!(
        organization_failure.ends_with("status 500"),
        "{organization_failure}"
    );
    assert!(response.data[3].key.is_none());
    let generated = response.data[4].user_id.as_deref().unwrap();
    assert_ne!(generated, "00000000-0000-0000-0000-000000000000");
}
