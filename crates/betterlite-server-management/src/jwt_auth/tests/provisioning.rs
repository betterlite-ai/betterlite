use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_db_teams::admin::AttachedTeam;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::super::admin::{AdminTeamAttach, ClaimIdentitySource};
use super::super::identity::ClaimIdentity;
use super::support::{
    ADMIN_CLAIMS, PRESENTED, RecordingTeam, USER_CLAIMS, claims_settings, context, jwt_backend,
    tenant_result, verified,
};

#[derive(Default)]
struct UpsertSeen(Mutex<Vec<Option<bool>>>);

#[async_trait]
impl AdminTeamAttach for UpsertSeen {
    async fn attach(
        &self,
        _route: &str,
        _headers: &BTreeMap<String, String>,
        team_id_upsert: Option<bool>,
    ) -> Option<AttachedTeam> {
        self.0.lock().unwrap().push(team_id_upsert);
        None
    }
}

struct ClaimUser;

#[async_trait]
impl ClaimIdentitySource for ClaimUser {
    async fn identity(&self, _claims: &VerifiedClaims) -> Result<ClaimIdentity, Box<AuthFailure>> {
        Ok(ClaimIdentity {
            user_id: Some("admin-1".to_owned()),
            user_object: Some(serde_json::from_str(r#"{"user_id":"admin-1"}"#).unwrap()),
            agent_id: None,
        })
    }
}

// authorize_jwt hands get_objects user_id_upsert and syncs teams only when the normal admission passes _JWTProvisioning
#[rstest]
#[case::admission(true, Some(true))]
#[case::credential_read(false, None)]
#[tokio::test]
async fn the_team_stage_provisions_only_when_asked(
    #[case] provisioning: bool,
    #[case] expected: Option<bool>,
) {
    let mut settings = claims_settings();
    settings.claims.user_id_upsert = true;
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let backend = jwt_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        Arc::clone(&team),
    );
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    backend
        .authorize(
            SecretString::from(PRESENTED),
            context(&headers, &query, &body),
            provisioning,
        )
        .await
        .unwrap();
    assert_eq!(team.call_count(), 1);
    assert_eq!(team.first_provisioning(), expected);
}

// with no provisioning the admin result takes _resolve_claim_identity's user and the header team is never upserted
#[rstest]
#[case::admission(true, Some(true), None)]
#[case::credential_read(false, Some(false), Some("admin-1"))]
#[tokio::test]
async fn the_admin_path_loads_its_user_by_the_provisioning_mode(
    #[case] provisioning: bool,
    #[case] upsert: Option<bool>,
    #[case] user_id: Option<&str>,
) {
    let mut settings = claims_settings();
    settings.teams.team_id_upsert = true;
    settings.routes.admin_allowed_routes = vec!["openai_routes".to_owned()];
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let mut backend = jwt_backend(
        &settings,
        verified(ADMIN_CLAIMS, &settings),
        Arc::clone(&team),
    );
    let attach = Arc::new(UpsertSeen::default());
    let attached: Arc<dyn AdminTeamAttach> = Arc::<UpsertSeen>::clone(&attach);
    backend.attach = Some(attached);
    backend.admin_identity = Some(Arc::new(ClaimUser));
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let key = backend
        .authorize(
            SecretString::from(PRESENTED),
            context(&headers, &query, &body),
            provisioning,
        )
        .await
        .unwrap();
    assert!(key.is_proxy_admin);
    assert_eq!(key.user_object.map(|user| user.user_id).as_deref(), user_id);
    assert_eq!(*attach.0.lock().unwrap(), vec![upsert]);
    assert_eq!(team.call_count(), 0);
}
