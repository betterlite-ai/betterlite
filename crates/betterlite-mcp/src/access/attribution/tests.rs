#![cfg(test)]

use super::attributing_source;
use crate::access::SourceGrant;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::source_identity;
use std::collections::BTreeSet;

#[test]
fn user_wins_and_team_selection_is_lexical() {
    let team = |name: &str| SourceGrant {
        source: UserAPIKeyAuth::construct(AuthInput::Dict(
            serde_json::from_str(&format!(r#"{{"team_id":"{name}"}}"#)).unwrap(),
        ))
        .unwrap(),
        servers: BTreeSet::from(["server".to_owned()]),
    };
    let mut grants = vec![team("z"), team("a")];
    assert_eq!(
        source_identity(&attributing_source(&grants, "server").unwrap().source).team_id,
        Some("a")
    );
    assert!(attributing_source(&grants, "unknown").is_none());
    grants.push(SourceGrant {
        source: UserAPIKeyAuth::construct(AuthInput::Dict(Default::default())).unwrap(),
        servers: BTreeSet::from(["server".to_owned()]),
    });
    assert!(attributing_source(&grants, "server").is_none());
    assert!(attributing_source(&[], "server").is_none());
}
