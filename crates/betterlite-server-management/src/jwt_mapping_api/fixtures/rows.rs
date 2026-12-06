use std::collections::BTreeMap;

use betterlite_auth::auth_identity::records::CredentialRef;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::AuthContext;
use chrono::{DateTime, TimeZone as _, Utc};

use super::super::types::JwtMappingRow;

pub fn fixed_time(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, hour, 0, 0)
        .single()
        .expect("a valid timestamp")
}

pub fn mapping_row(id: &str, claim_name: &str, claim_value: &str) -> JwtMappingRow {
    JwtMappingRow {
        id: id.to_owned(),
        jwt_issuer: String::new(),
        jwt_claim_name: claim_name.to_owned(),
        jwt_claim_value: claim_value.to_owned(),
        token: "hashed-token".to_owned(),
        description: None,
        is_active: true,
        created_at: fixed_time(0),
        updated_at: fixed_time(0),
        created_by: Some("seed".to_owned()),
        updated_by: Some("seed".to_owned()),
    }
}

pub fn caller(user_id: &str, role: UserRole) -> UserAPIKeyAuth {
    caller_context(user_id, role)
        .principal
        .source_key
        .0
        .expect("the fixture key")
}

pub fn caller_context(user_id: &str, role: UserRole) -> AuthContext {
    let fields = BTreeMap::from([
        (
            "api_key".to_owned(),
            JsonData::String("sk-management-caller".to_owned()),
        ),
        ("user_id".to_owned(), JsonData::String(user_id.to_owned())),
        ("user_role".to_owned(), JsonData::String(role.to_string())),
    ]);
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("a valid caller");
    let projection = Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: Some(user_id),
        scopes: &[],
        credential_ref: Some(CredentialRef {
            key_id: None,
            token_id: Some("sk-management-caller".to_owned()),
        }),
        network: None,
    };
    AuthContext {
        principal: principal_from_key(&auth, projection),
    }
}
