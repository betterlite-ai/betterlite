#![cfg(test)]

use super::super::{Engine, creation_identity, tests::Groups};
use super::{Effects, Invitations, Placeholder};
use crate::alerting::runtime::email::LegacyEmailPort;
use crate::key_persistence::input::{GenerateKeyInput, RequestType, TableName};
use crate::routes::{team_create, team_member_delete, team_member_writes};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::budget_email::{BudgetEmailError, event::WebhookEvent};
use betterlite_server_management::key_event_sinks::ports::KeyCreatedMailer as _;
use betterlite_server_management::member_request_contracts::members::OrganizationMemberAddRequest;
use betterlite_server_management::organization_members::service::{
    MemberAccess as _, MemberCaller,
};
use betterlite_server_management::proxy_request_contracts::user::NewUserRequest;
use betterlite_server_management::user_delete::hook::{CreatedUser, created_event};
use betterlite_server_management::user_fields::membership::{
    OrganizationAddCall, OrganizationMemberAdder as _,
};
use betterlite_server_management::user_management::{CreateEffects as _, fields::Fields};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn placeholder_fields() {
    let user:Placeholder=serde_json::from_str(r#"{"user_id":"id","user_email":"a@b.com","user_alias":"A","user_role":"internal_user",
    "metadata":{"a":1},"models":["chat"],"max_budget":12,"budget_duration":"1d","team_id":"ops",
    "object_permission_id":"perm","tpm_limit":20,"rpm_limit":7,"max_parallel_requests":3,"model_max_budget":{"chat":2}}"#).unwrap();
    let input = GenerateKeyInput::from(user);
    assert_eq!(input.request_type, RequestType::User);
    assert_eq!(input.table_name, Some(TableName::User));
    assert_eq!(input.user_id.as_deref(), Some("id"));
    assert_eq!(input.user_email.as_deref(), Some("a@b.com"));
    assert_eq!(input.user_alias.as_deref(), Some("A"));
    assert_eq!(input.user_role.as_deref(), Some("internal_user"));
    assert!(input.metadata.0.unwrap().contains_key("a"));
    assert_eq!(input.models, ["chat"]);
    assert_eq!(input.max_budget.unwrap().to_string(), "12");
    assert_eq!(input.budget_duration.as_deref(), Some("1d"));
    assert_eq!(input.team_id.as_deref(), Some("ops"));
    assert_eq!(input.object_permission_id.as_deref(), Some("perm"));
    assert_eq!(input.tpm_limit, Some(20));
    assert_eq!(input.rpm_limit, Some(7));
    assert_eq!(input.max_parallel_requests, Some(3));
    assert!(input.model_max_budget.0.unwrap().contains_key("chat"));
}

#[test]
fn empty_user_maps() {
    let user: Placeholder =
        serde_json::from_str(r#"{"user_id":"id","user_email":"a@b.com"}"#).unwrap();
    let input = GenerateKeyInput::from(user);
    assert_eq!(input.aliases.0, Some(Fields::new()));
    assert_eq!(input.config.0, Some(Fields::new()));
    assert_eq!(input.permissions.0, Some(Fields::new()));
    assert_eq!(input.model_max_budget.0, Some(Fields::new()));
}

#[tokio::test]
async fn membership_and_audit() {
    let db = Groups::open("", "").await;
    let engine = Engine {
        create: Arc::new(team_create::engine::build(&db.server)),
        add: team_member_writes::enrollment(&db.server).0,
        remove: team_member_delete::engine::build(&db.server),
        server: Arc::clone(&db.server),
    };
    let effects = Effects {
        engine: &engine,
        store: &db.store,
    };
    let mut fields = Fields::from([("object_permission".to_owned(), JsonData::Null)]);
    effects.object_permission(&mut fields).await.unwrap();
    assert!(fields.is_empty());
    let caller = MemberCaller {
        admin_view: false,
        user_role: None,
        user_id: None,
    };
    effects.verify("org", &caller).await.unwrap_err();
    let (auth, _principal) = creation_identity().unwrap();
    check_organization(&effects, &auth).await;
    let user: NewUserRequest =
        serde_json::from_str(r#"{"user_id":"ivy","auto_create_key":false}"#).unwrap();
    fields.insert("user_id".to_owned(), JsonData::String("ivy".to_owned()));
    let tasks = &db.server.auth_key_lookup.tasks;
    let before = tasks.len();
    effects.schedule_hook(&user, &fields, &auth);
    assert!(tasks.len() > before);
    drop(engine);
    db.close().await;
}

async fn check_organization(effects: &Effects<'_>, auth: &UserAPIKeyAuth) {
    let value = serde_json::from_str(
        r#"{"organization_id":"absent","member":[{"user_id":"ivy","role":"internal_user"}]}"#,
    )
    .unwrap();
    let request = OrganizationMemberAddRequest::from_value(&value).unwrap();
    effects
        .add_member(OrganizationAddCall {
            request: &request,
            caller: auth,
            path: "/user/new",
        })
        .await
        .unwrap_err();
}

struct Delivery {
    sent: AtomicBool,
}

#[async_trait]
impl LegacyEmailPort for Delivery {
    async fn send_budget_email(
        &self,
        _event: &WebhookEvent,
        _alert_type: AlertType,
    ) -> Result<(), BudgetEmailError> {
        panic!("Unexpected budget email")
    }

    async fn send_key_invitation_email(&self, event: &WebhookEvent) -> bool {
        assert_eq!(event.user_id.as_deref(), Some("ivy"));
        self.sent.store(true, Ordering::SeqCst);
        true
    }
}

#[tokio::test]
async fn invitation_delivery() {
    let db = Groups::open("", "").await;
    let runtime = db.server.shared.proxy_logging.slack_alerting();
    let delivery = Arc::new(Delivery {
        sent: AtomicBool::new(false),
    });
    runtime
        .attach_email_port(Arc::<Delivery>::clone(&delivery))
        .unwrap();
    let created = CreatedUser {
        token: None,
        spend: None,
        max_budget: None,
        user_id: Some("ivy".to_owned()),
        user_email: None,
        team_id: None,
        key_alias: None,
    };
    let event = created_event(&created);
    Invitations(runtime).send(event).await;
    assert!(delivery.sent.load(Ordering::SeqCst));
    db.close().await;
}
