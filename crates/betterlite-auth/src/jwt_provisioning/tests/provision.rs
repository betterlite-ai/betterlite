use std::sync::Arc;

use betterlite_config::sections::jwt_settings::Settings;

use crate::jwt_claims::settings::JwtAuthSettings;
use crate::jwt_provisioning::fixtures::rows::{
    claims, jwt_auth_settings, jwt_settings, team_row, user_row,
};
use crate::jwt_provisioning::fixtures::support::{
    IdentityWorld, RecordingEndUsers, RecordingOrgStore, log, org_lookup, recorded,
};
use crate::jwt_provisioning::fixtures::writes::{RecordingCache, RecordingWrites};
use crate::jwt_provisioning::objects::ObjectReads;
use crate::jwt_provisioning::{ProvisioningDeps, ProvisioningRequest, provision};

// authorize_jwt's provisioning half end to end: the identity read, the roster patch and the team add.
#[tokio::test]
async fn provision_runs_the_whole_half() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log))
        .with_user(Ok(Some(user_row(r#"{"user_id":"user-1"}"#))))
        .with_membership(Ok(None));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let sync = provision_settings();
    let auth = claim_settings();
    let token = claims(r#"{"sub":"user-1","team_ids":["team-1"]}"#, &auth);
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
    let events = recorded(&log);
    assert_eq!(events[0], "user:user-1:None:user-1:false");
    assert_eq!(events[1], "membership:user-1:team-1");
    assert_eq!(events[4], "add:user-1:team-1:proxy_admin");
}

fn provision_settings() -> Settings {
    let mut settings = jwt_settings(None);
    settings.sync.sync_user_role_and_teams = true;
    settings
}

// The claim readers' own settings: the claim-path team fields are B760's, not the config section's.
fn claim_settings() -> JwtAuthSettings {
    jwt_auth_settings(
        r#"{"user_id_jwt_field":"sub","team_ids_jwt_field":"team_ids","team_id_jwt_field":"team_id"}"#,
    )
}
