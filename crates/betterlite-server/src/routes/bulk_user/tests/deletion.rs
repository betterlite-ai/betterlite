use std::collections::BTreeMap;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::user_contracts::bulk_delete::BulkDeleteUsersResponse;
use rstest::rstest;
use tokio_postgres::Client;

use super::{application, database, request};

#[rstest]
#[case::ordinary("ordinary", StatusCode::FORBIDDEN)]
#[case::scoped("admin", StatusCode::OK)]
#[tokio::test]
async fn production_permissions_and_audit(#[case] user: &str, #[case] expected: StatusCode) {
    let (fixture, client, connections) = database().await;
    seed(&client).await;
    let state = application(&fixture);
    let response = request(
        &state,
        r#"{"user_ids":["inside","outside"]}"#,
        Some(caller(user)),
        Some("delegate"),
    )
    .await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, expected, "{body}");
    if expected == StatusCode::OK {
        let deleted: BulkDeleteUsersResponse = serde_json::from_str(&body).unwrap();
        assert!(deleted.data.first().unwrap().success);
        assert!(!deleted.data.get(1).unwrap().success);
        let audit = client.query_one(r#"SELECT changed_by FROM "LiteLLM_AuditLog" WHERE object_id='inside' AND action='deleted'"#, &[]).await.unwrap();
        assert_eq!(audit.get::<_, String>(0), "delegate");
    } else {
        assert!(body.contains("urn:litellm:error:forbidden"));
    }
    drop(client);
    drop(connections);
    fixture.close_async().await.unwrap();
}

fn caller(user: &str) -> AuthContext {
    let mut fields: BTreeMap<String, JsonData> = serde_json::from_str(
        r#"{"user_role":"internal_user","metadata":{"allow_litellm_changed_by_header":true}}"#,
    )
    .unwrap();
    fields.insert("user_id".to_owned(), JsonData::String(user.to_owned()));
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    AuthContext {
        principal: principal_from_key(
            &auth,
            Projection {
                auth_method: AuthMethod::ApiKey,
                issuer: None,
                subject_fallback: None,
                scopes: &[],
                credential_ref: None,
                network: None,
            },
        ),
    }
}

async fn seed(client: &Client) {
    client.batch_execute(r#"
        INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('admin','org_admin'),('ordinary','internal_user'),('inside','internal_user'),('outside','internal_user');
        INSERT INTO "LiteLLM_BudgetTable" (budget_id,created_by,updated_by) VALUES ('budget','admin','admin');
        INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,created_by,updated_by) VALUES ('org','Org','budget','admin','admin');
        INSERT INTO "LiteLLM_OrganizationMembership" (organization_id,user_id,user_role) VALUES ('org','admin','org_admin'),('org','inside','internal_user');
    "#).await.unwrap();
}
