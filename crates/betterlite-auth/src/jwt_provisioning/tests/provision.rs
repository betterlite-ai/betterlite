use std::sync::Arc;

use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::UserRole as ConfiguredRole;

use crate::jwt_claims::settings::JwtAuthSettings;
use crate::jwt_provisioning::fixtures::rows::{
    claims, jwt_auth_settings, jwt_settings, role_map, team_row, user_row,
};
use crate::jwt_provisioning::fixtures::writes::{RecordingCache, RecordingWrites};
use crate::jwt_provisioning::fixtures::{
    IdentityWorld, RecordingEndUsers, RecordingOrgStore, log, org_lookup, recorded,
};
use crate::jwt_provisioning::objects::ObjectReads;
use crate::jwt_provisioning::{ProvisioningDeps, ProvisioningRequest, provision};

// authorize_jwt's provisioning half end to end: the identity read, the role sync, the roster patch and the team add.
#[tokio::test]
async fn provision_runs_the_whole_half() {
    let log = log();
    let world = IdentityWorld::new(log.clone())
        .with_user(Ok(Some(user_row(
            r#"{"user_id":"user-1","teams":[],"user_role":null}"#,
        ))))
        .with_membership(Ok(None));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(log.clone())));
    let end_users = RecordingEndUsers::new(log.clone());
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let writes = RecordingWrites::new(log.clone());
    let cache = RecordingCache::new(log.clone(), 60.0_f64);
    let sync = provision_settings();
    let auth = claim_settings();
    let token = claims(
        r#"{"sub":"user-1","roles":["admin"],"team_ids":["team-1"]}"#,
        &auth,
    );
    let request = ProvisioningRequest {
        team_id: Some(String::from("team-1")),
        team: Some(team_row(r#"{"team_id":"team-1"}"#)),
        user_id_upsert: None,
    };
    let deps = ProvisioningDeps {
        settings: &sync,
        reads,
        writes: &writes,
        cache: &cache,
        database_connected: true,
    };
    let objects = provision(&token, &request, deps).await.unwrap();
    assert_eq!(objects.user.unwrap().user_id, "user-1");
    assert_eq!(
        recorded(&log),
        [
            "user:user-1:None:user-1:false",
            "membership:user-1:team-1",
            "role:user-1:proxy_admin",
            "cache:user-1:60::proxy_admin",
            "patch:user-1:[\"team-1\"]:[]",
            "cache:user-1:60:team-1:proxy_admin",
            "add:user-1:team-1:proxy_admin",
        ]
    );
}

fn provision_settings() -> Settings {
    let mut settings = jwt_settings(Some(vec![role_map("admin", ConfiguredRole::ProxyAdmin)]));
    settings.sync.sync_user_role_and_teams = true;
    settings.rbac.roles_jwt_field = Some(String::from("roles"));
    settings
}

// The claim readers' own settings: the claim-path team fields are B760's, not the config section's.
fn claim_settings() -> JwtAuthSettings {
    jwt_auth_settings(
        r#"{"user_id_jwt_field":"sub","team_ids_jwt_field":"team_ids","team_id_jwt_field":"team_id"}"#,
    )
}
