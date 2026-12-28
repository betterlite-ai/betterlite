#![cfg(test)]
use super::access::ServerAccess;
use super::{
    AuthorizedJwt, JwtAdmission, JwtFault, JwtIdentity, JwtKeyMapping, WriteChecks, WriteDenied,
};
use crate::mcp::active_subjects::{
    ActiveSubjectSettings, ActiveSubjects, IdentityLookup, SubjectReadError, SubjectStore,
    UserRowSource,
};
use crate::mcp::outbound_credentials::WallClock;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_mcp::ui_session::UiSessionError;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_management::cli_team_grants::records::CliSsoTeamDetail;
use chrono::{DateTime, Utc};
use http::{HeaderMap, Method};
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

pub(crate) fn key(fields: &str) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}
pub(crate) struct Store {
    pub(crate) key: Result<UserAPIKeyAuth, SubjectReadError>,
    pub(crate) owner: Option<LiteLLMUserTable>,
}
impl WallClock for Store {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1_780_000_000, 0).unwrap()
    }
}
impl SubjectStore for Store {
    fn now(&self) -> DateTime<Utc> {
        WallClock::now(self)
    }
    fn has_database(&self) -> bool {
        true
    }
    fn key_by_hash(
        &self,
        _hash: &str,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, SubjectReadError>> {
        ready(self.key.clone())
    }
    fn user_by_id(
        &self,
        _id: &str,
        _source: UserRowSource,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, SubjectReadError>> {
        ready(Ok(self.owner.clone()))
    }
    fn identity_by_hash(&self, _hash: &str) -> impl Future<Output = IdentityLookup> {
        ready(IdentityLookup::NotFound)
    }
    fn team_details(
        &self,
        _teams: &[String],
    ) -> impl Future<Output = Option<Vec<CliSsoTeamDetail>>> {
        ready(None)
    }
}
pub(crate) fn subjects(fields: &str) -> ActiveSubjects<Store> {
    ActiveSubjects {
        store: Store {
            key: Ok(key(fields)),
            owner: None,
        },
        settings: ActiveSubjectSettings::default(),
        secret: None,
        clock: Arc::new(Store {
            key: Err(SubjectReadError::Other),
            owner: None,
        }),
        nonces: Arc::new(OsNonces),
    }
}
pub(crate) struct Jwt {
    pub(crate) enabled: bool,
    pub(crate) mapping: bool,
    pub(crate) mapped: Result<JwtKeyMapping, JwtFault>,
    pub(crate) user: Option<LiteLLMUserTable>,
    pub(crate) fault: Option<JwtFault>,
    pub(crate) calls: Mutex<Vec<String>>,
}
impl JwtAdmission for Jwt {
    fn enabled(&self) -> bool {
        self.enabled
    }
    fn mapping_configured(&self) -> bool {
        self.mapping
    }
    fn map_to_key(
        &self,
        _token: &SecretString,
    ) -> impl Future<Output = Result<JwtKeyMapping, JwtFault>> {
        self.calls.lock().unwrap().push("map".to_owned());
        ready(self.mapped.clone())
    }
    fn resolve_identity(
        &self,
        _token: &SecretString,
    ) -> impl Future<Output = Result<JwtIdentity, JwtFault>> {
        self.calls.lock().unwrap().push("identity".to_owned());
        if let Some(error) = &self.fault {
            return ready(Err(error.clone()));
        }
        ready(Ok(JwtIdentity {
            user_id: Some("user".to_owned()),
            user_object: self.user.clone(),
        }))
    }
    fn authorize(
        &self,
        _token: &SecretString,
        request: super::AuthRequest<'_>,
    ) -> impl Future<Output = Result<AuthorizedJwt, JwtFault>> {
        assert_eq!(request.method, &METHOD);
        assert_eq!(request.headers, &headers("a.b.c"));
        self.calls
            .lock()
            .unwrap()
            .push(request.write_route.unwrap().to_owned());
        if let Some(error) = &self.fault {
            return ready(Err(error.clone()));
        }
        ready(Ok(AuthorizedJwt {
            user_object: self.user.clone(),
            key: key(r#"{"user_id":"user"}"#),
        }))
    }
}
pub(crate) fn jwt() -> Jwt {
    Jwt {
        enabled: true,
        mapping: false,
        mapped: Ok(JwtKeyMapping::NotMapped),
        user: None,
        fault: None,
        calls: Mutex::new(Vec::new()),
    }
}
pub(crate) struct Checks(pub(crate) bool);
impl WriteChecks for Checks {
    fn admit_write(
        &self,
        _auth: &UserAPIKeyAuth,
        route: &str,
    ) -> impl Future<Output = Result<(), WriteDenied>> {
        assert_eq!(route, "/v1/mcp/server/server/oauth-user-credential");
        ready(if self.0 {
            Ok(())
        } else {
            Err(WriteDenied::Rejected)
        })
    }
}
impl ServerAccess for Checks {
    fn can_access(
        &self,
        _auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> impl Future<Output = Result<bool, UiSessionError>> {
        assert_eq!(server_id, "server");
        ready(Ok(self.0))
    }
}
pub(crate) fn headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", token.parse().unwrap());
    headers
}
pub(crate) const METHOD: Method = Method::POST;
