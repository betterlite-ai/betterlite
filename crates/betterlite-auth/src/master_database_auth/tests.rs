#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_db::identity_rows::end_user::Region;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::ValidationFailure;
use crate::auth_key_validation::tests::support::{
    DepsOptions, Harness as ValidationHarness, START, dec, instant, key, payload,
};
use crate::auth_model_budgets::end_user::EndUserParams;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::user_roles::UserRole;

use super::ports::{
    ConfiguredMaster, MasterDatabaseDependencies, MasterKeyCacheSink, MasterKeyResolver,
    PresentedCredential,
};
use super::{MasterDatabaseRequest, MasterOutcome, is_master_record, resolve_with_state};

const HINT: &str = " This key has the structure of a JWT, but JWT auth is not enabled on this proxy, so it was treated as a virtual key. Set `enable_jwt_auth: true` under `general_settings` in your proxy config to authenticate with JWTs.";
const LONG_KEY: &str = "sk-abcdefghijklmnop1234";

fn secret(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

fn request(presented: PresentedCredential) -> MasterDatabaseRequest {
    MasterDatabaseRequest {
        presented,
        is_master_key_valid: false,
        resolved_token: None,
        request_data: JsonObject::new(),
        route: "/chat/completions".to_owned(),
        start_time: instant(START),
        parent_otel_span: None,
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    }
}

fn proxy_failure(error_type: ProxyErrorTypes, code: ExceptionCode) -> AuthFailure {
    AuthFailure::Proxy {
        exception: ProxyException::new(ProxyExceptionInit {
            message: "the identity store exploded".to_owned(),
            error_type: error_type.to_string(),
            param: None,
            code,
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }),
        invalid_virtual_key: false,
    }
}

fn api_key(token: &UserAPIKeyAuth) -> Option<String> {
    token
        .extra
        .api_key
        .0
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned())
}

#[derive(Default)]
struct ResolverFake {
    hashed: Mutex<Vec<String>>,
    answer: Mutex<Option<Result<UserAPIKeyAuth, AuthFailure>>>,
}

impl ResolverFake {
    fn returns(&self, token: UserAPIKeyAuth) {
        *self.answer.lock().unwrap() = Some(Ok(token));
    }

    fn fails(&self, failure: AuthFailure) {
        *self.answer.lock().unwrap() = Some(Err(failure));
    }

    fn hashed(&self) -> Vec<String> {
        self.hashed.lock().unwrap().clone()
    }
}

#[async_trait]
impl MasterKeyResolver for ResolverFake {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.hashed.lock().unwrap().push(hashed_token.to_owned());
        self.answer
            .lock()
            .unwrap()
            .take()
            .expect("the resolver has a scripted answer")
    }
}

#[derive(Default)]
struct CacheFake {
    scheduled: Mutex<Vec<(String, UserAPIKeyAuth)>>,
}

impl CacheFake {
    fn scheduled(&self) -> Vec<(String, UserAPIKeyAuth)> {
        self.scheduled.lock().unwrap().clone()
    }
}

impl MasterKeyCacheSink for CacheFake {
    fn schedule(&self, hashed_token: String, token: &UserAPIKeyAuth) {
        self.scheduled
            .lock()
            .unwrap()
            .push((hashed_token, token.clone()));
    }
}

struct MasterHarness {
    validation: ValidationHarness,
    master: ConfiguredMaster,
    enable_jwt_auth: bool,
    resolver: ResolverFake,
    cache: CacheFake,
    options: DepsOptions,
}

impl MasterHarness {
    fn new(master: ConfiguredMaster) -> Self {
        Self {
            validation: ValidationHarness::new(),
            master,
            enable_jwt_auth: false,
            resolver: ResolverFake::default(),
            cache: CacheFake::default(),
            options: DepsOptions::default(),
        }
    }

    fn text_master() -> Self {
        Self::new(ConfiguredMaster::Text(secret("sk-master")))
    }

    async fn run(
        &self,
        request: MasterDatabaseRequest,
    ) -> Result<MasterOutcome, Box<ValidationFailure>> {
        let validation = self.validation.deps(self.options);
        let deps = MasterDatabaseDependencies {
            master_key: &self.master,
            enable_jwt_auth: self.enable_jwt_auth,
            resolver: &self.resolver,
            cache: &self.cache,
            validation: &validation,
        };
        Box::pin(resolve_with_state(&deps, request)).await
    }
}

#[tokio::test]
async fn master_wrong_type500() {
    let harness = MasterHarness::new(ConfiguredMaster::NonString("int".to_owned()));
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret("sk-user")))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Http {
        detail,
        status_code,
        invalid_virtual_key,
        ..
    } = error
    else {
        panic!("a nonstring master is an HTTPException");
    };
    assert_eq!(status_code, 500_u16);
    assert_eq!(
        detail,
        "Master key must be a valid string. Current type=<class 'int'>"
    );
    assert!(!invalid_virtual_key);
    assert!(harness.resolver.hashed().is_empty());
    assert!(harness.cache.scheduled().is_empty());
}

#[tokio::test]
async fn master_alias_and_admin_identity() {
    let harness = MasterHarness::text_master();
    let mut request = request(PresentedCredential::Text(secret("sk-user")));
    request.is_master_key_valid = true;
    request.end_user_params = EndUserParams {
        end_user_id: Some("eu".to_owned()),
        end_user_tpm_limit: Some(3_i64),
        end_user_rpm_limit: None,
        end_user_tpd_limit: None,
        end_user_max_budget: None,
        end_user_model_max_budget: None,
        allowed_model_region: Some(Region::Us),
    };
    let outcome = Box::pin(harness.run(request)).await.unwrap();
    assert_eq!(
        api_key(&outcome.token),
        Some("litellm_proxy_master_key".to_owned())
    );
    assert!(matches!(
        outcome.token.extra.user_role.as_ref(),
        Some(UserRole::ProxyAdmin)
    ));
    assert_eq!(
        outcome.token.view.token.user_id.as_deref(),
        Some("default_user_id")
    );
    assert!(outcome.token.extra.provenance.via_virtual_key);
    assert_eq!(outcome.token.view.end_user_id.as_deref(), Some("eu"));
    assert_eq!(outcome.token.view.end_user_tpm_limit, Some(3_i64));
    assert!(matches!(
        outcome.token.extra.allowed_model_region.as_ref(),
        Some(Region::Us)
    ));
    assert!(outcome.token.extra.user_email.is_none());
    assert!(outcome.token.extra.user_spend.is_none());
    assert!(harness.resolver.hashed().is_empty());
    assert_eq!(
        harness.validation.service.events.lock().unwrap().len(),
        1_usize
    );
}

#[tokio::test]
async fn cache_scheduled_before_enduser_overlay() {
    let harness = MasterHarness::text_master();
    let mut request = request(PresentedCredential::Text(secret("sk-user")));
    request.is_master_key_valid = true;
    request.end_user_params = EndUserParams {
        end_user_id: Some("eu".to_owned()),
        end_user_tpm_limit: Some(4_i64),
        end_user_rpm_limit: None,
        end_user_tpd_limit: None,
        end_user_max_budget: None,
        end_user_model_max_budget: None,
        allowed_model_region: None,
    };
    let outcome = Box::pin(harness.run(request)).await.unwrap();
    let scheduled = harness.cache.scheduled();
    assert_eq!(scheduled.len(), 1_usize);
    assert_eq!(scheduled[0].0, hash_token("sk-master"));
    let cached = &scheduled[0].1;
    assert_eq!(api_key(cached), Some("litellm_proxy_master_key".to_owned()));
    assert_eq!(
        cached.view.token.user_id.as_deref(),
        Some("default_user_id")
    );
    assert!(matches!(
        cached.extra.user_role.as_ref(),
        Some(UserRole::ProxyAdmin)
    ));
    assert_eq!(cached.view.end_user_id.as_deref(), Some("eu"));
    assert_eq!(cached.view.end_user_tpm_limit, Some(4_i64));
    // the cache copy is taken before the final via_virtual_key mutation
    assert!(!cached.extra.provenance.via_virtual_key);
    assert!(outcome.token.extra.provenance.via_virtual_key);
    assert_eq!(outcome.token.view.end_user_id.as_deref(), Some("eu"));
    assert_eq!(outcome.token.view.end_user_tpm_limit, Some(4_i64));
}

#[tokio::test]
async fn nonmaster_master_only_error() {
    let harness = MasterHarness::text_master();
    let mut request = request(PresentedCredential::Text(secret("sk-user")));
    request.route = "/global/spend/reset".to_owned();
    let error = Box::pin(harness.run(request))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Tried to access route=/global/spend/reset, which is only for MASTER KEY"
    );
    assert!(harness.resolver.hashed().is_empty());
}

#[tokio::test]
async fn missing_db400_before_supplied_token() {
    let mut harness = MasterHarness::text_master();
    harness.options = DepsOptions {
        has_database: false,
        has_router: false,
    };
    let mut request = request(PresentedCredential::Text(secret("sk-user")));
    request.resolved_token = Some(key(r#"{"token":"sk-supplied"}"#));
    let error = Box::pin(harness.run(request))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Proxy { exception, .. } = error else {
        panic!("no database is a ProxyException");
    };
    assert_eq!(exception.error_type, "no_db_connection");
    assert_eq!(exception.code, "400");
    assert_eq!(exception.message, "No connected db.");
    assert!(harness.resolver.hashed().is_empty());
    assert!(harness.validation.log.events().is_empty());
}

#[tokio::test]
async fn supplied_token_skips_lookup_and_overlay() {
    let harness = MasterHarness::text_master();
    let mut request = request(PresentedCredential::Text(secret("sk-presented")));
    request.resolved_token = Some(key(r#"{"token":"sk-supplied","user_id":"u1"}"#));
    request.end_user_params = EndUserParams {
        end_user_id: Some("eu".to_owned()),
        end_user_tpm_limit: Some(4_i64),
        end_user_rpm_limit: None,
        end_user_tpd_limit: None,
        end_user_max_budget: None,
        end_user_model_max_budget: None,
        allowed_model_region: None,
    };
    let outcome = Box::pin(harness.run(request)).await.unwrap();
    assert!(harness.resolver.hashed().is_empty());
    assert_eq!(
        api_key(&outcome.token),
        Some("1bb35c622bf308d9b8b02840ba02afc6c261289737bdaf914c5b0c592e34a462".to_owned())
    );
    assert!(outcome.token.view.end_user_id.is_none());
    assert!(outcome.token.view.end_user_tpm_limit.is_none());
    assert_eq!(
        harness.validation.log.events(),
        vec!["access", "prefetch", "user"]
    );
}

#[rstest]
#[case::short("abc", "****")]
#[case::exactly_eight("abcdefgh", "****")]
#[case::nine("abcdefghi", "abcd****fghi")]
#[case::twelve("abcdefghijkl", "abcd****ijkl")]
#[tokio::test]
async fn invalid_prefix_mask_length8_boundary(#[case] presented: &str, #[case] masked: &str) {
    let harness = MasterHarness::text_master();
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret(presented)))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Http {
        detail,
        status_code,
        invalid_virtual_key,
        ..
    } = error
    else {
        panic!("a key without the prefix is an HTTPException");
    };
    assert_eq!(status_code, 401_u16);
    assert!(invalid_virtual_key);
    assert_eq!(
        detail,
        format!(
            "betterlite Virtual Key expected. Received={masked}, expected to start with 'sk-'."
        )
    );
    assert!(harness.resolver.hashed().is_empty());
}

#[rstest]
#[case::disabled_jwt_structure("aaa.bbb.ccc", false, "aaa.****.ccc", true)]
#[case::enabled_jwt_auth("aaa.bbb.ccc", true, "aaa.****.ccc", false)]
#[case::two_segments("aaa.bbb", false, "****", false)]
#[case::four_segments("aaa.bbb.ccc.ddd", false, "aaa.****.ddd", false)]
#[tokio::test]
async fn jwt_hint_only_when_disabled_and_structural(
    #[case] presented: &str,
    #[case] enable_jwt_auth: bool,
    #[case] masked: &str,
    #[case] hinted: bool,
) {
    let mut harness = MasterHarness::text_master();
    harness.enable_jwt_auth = enable_jwt_auth;
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret(presented)))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Http { detail, .. } = error else {
        panic!("a key without the prefix is an HTTPException");
    };
    let hint = if hinted { HINT } else { "" };
    assert_eq!(
        detail,
        format!(
            "betterlite Virtual Key expected. Received={masked}, expected to start with 'sk-'.{hint}"
        )
    );
    assert!(harness.resolver.hashed().is_empty());
}

#[tokio::test]
async fn invalid_prefix_provenance() {
    let harness = MasterHarness::text_master();
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret("abcdefgh")))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Http {
        detail,
        invalid_virtual_key,
        ..
    } = error
    else {
        panic!("a key without the prefix is an HTTPException");
    };
    assert!(invalid_virtual_key);
    assert!(detail.starts_with("betterlite Virtual Key expected. Received=****"));
    assert!(harness.resolver.hashed().is_empty());
}

#[rstest]
#[case::nonstring(PresentedCredential::NonString("int".to_owned()), "object of type 'int' has no len()")]
#[case::missing(PresentedCredential::Missing, "object of type 'NoneType' has no len()")]
#[tokio::test]
async fn nonstring_warning_before_failure(
    #[case] credential: PresentedCredential,
    #[case] expected: &str,
) {
    let harness = MasterHarness::text_master();
    let error = Box::pin(harness.run(request(credential)))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert!(harness.resolver.hashed().is_empty());
}

#[tokio::test]
async fn hash_once_identity_trace() {
    let harness = MasterHarness::text_master();
    harness.resolver.returns(key(
        r#"{"token":"sk-resolved","expires":"2026-05-01T00:00:00+00:00"}"#,
    ));
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret(LONG_KEY)))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let expected = hash_token(LONG_KEY);
    assert_eq!(harness.resolver.hashed(), vec![expected.clone()]);
    let tail = expected.get(expected.len().saturating_sub(4)..).unwrap();
    let AuthFailure::Proxy { exception, .. } = error else {
        panic!("the expired resolved key is a ProxyException");
    };
    assert_eq!(exception.param, Some(format!("sk-...{tail}")));
}

#[rstest]
#[case::numeric_status(ExceptionCode::Status(401))]
#[case::string_status(ExceptionCode::Text("401".to_owned()))]
#[tokio::test]
async fn numeric_and_string401_rewrite(#[case] code: ExceptionCode) {
    let harness = MasterHarness::text_master();
    harness
        .resolver
        .fails(proxy_failure(ProxyErrorTypes::TokenNotFoundInDb, code));
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret(LONG_KEY)))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Proxy {
        exception,
        invalid_virtual_key,
    } = error
    else {
        panic!("the lookup failure is a ProxyException");
    };
    assert!(!invalid_virtual_key);
    assert_eq!(exception.error_type, "token_not_found_in_db");
    assert_eq!(exception.code, "401");
    assert_eq!(
        exception.message,
        "Authentication Error, Invalid proxy server token passed. Received API Key = sk-...1234. Unable to find token in cache or `LiteLLM_VerificationTokenTable`"
    );
}

#[tokio::test]
async fn other_identity_error_preserved() {
    Box::pin(identity_proxy_failure()).await;
    Box::pin(identity_other_failure()).await;
}

async fn identity_proxy_failure() {
    let harness = MasterHarness::text_master();
    harness.resolver.fails(proxy_failure(
        ProxyErrorTypes::InternalServerError,
        ExceptionCode::Status(500),
    ));
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret(LONG_KEY)))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Proxy { exception, .. } = error else {
        panic!("a non-401 ProxyException stays a ProxyException");
    };
    assert_eq!(exception.message, "the identity store exploded");
    assert_eq!(exception.code, "500");
}

async fn identity_other_failure() {
    let harness = MasterHarness::text_master();
    harness.resolver.fails(AuthFailure::Other {
        message: "db down".to_owned(),
        param: None,
    });
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret(LONG_KEY)))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    assert_eq!(error.to_string(), "db down");
}

#[tokio::test]
async fn missing_enduser_fields_clear_values() {
    let resolved = r#"{"token":"sk-resolved","end_user_id":"token-eu","end_user_tpm_limit":9,"end_user_rpm_limit":8,"end_user_tpd_limit":7,"end_user_max_budget":7,"end_user_model_max_budget":{"m":1},"allowed_model_region":"us"}"#;
    Box::pin(absent_end_user_fields(resolved)).await;
    Box::pin(present_end_user_fields(resolved)).await;
}

async fn absent_end_user_fields(resolved: &str) {
    let harness = MasterHarness::text_master();
    harness.resolver.returns(key(resolved));
    let outcome = Box::pin(harness.run(request(PresentedCredential::Text(secret(LONG_KEY)))))
        .await
        .unwrap();
    assert!(outcome.token.view.end_user_id.is_none());
    assert!(outcome.token.view.end_user_tpm_limit.is_none());
    assert!(outcome.token.view.end_user_rpm_limit.is_none());
    assert!(outcome.token.view.end_user_tpd_limit.is_none());
    assert!(outcome.token.extra.allowed_model_region.is_none());
    assert_eq!(outcome.token.view.end_user_max_budget, Some(dec(7)));
    assert_eq!(
        outcome.token.view.end_user_model_max_budget,
        Some(payload(r#"{"m":1}"#))
    );
}

async fn present_end_user_fields(resolved: &str) {
    let harness = MasterHarness::text_master();
    harness.resolver.returns(key(resolved));
    let mut request = request(PresentedCredential::Text(secret(LONG_KEY)));
    request.end_user_params = EndUserParams {
        end_user_id: Some("eu".to_owned()),
        end_user_tpm_limit: Some(3_i64),
        end_user_rpm_limit: None,
        end_user_tpd_limit: None,
        end_user_max_budget: None,
        end_user_model_max_budget: None,
        allowed_model_region: None,
    };
    let outcome = Box::pin(harness.run(request)).await.unwrap();
    assert_eq!(outcome.token.view.end_user_id.as_deref(), Some("eu"));
    assert_eq!(outcome.token.view.end_user_tpm_limit, Some(3_i64));
    assert!(outcome.token.view.end_user_rpm_limit.is_none());
}

#[tokio::test]
async fn validate_after_identity_mutation() {
    let harness = MasterHarness::text_master();
    harness
        .resolver
        .returns(key(r#"{"token":"sk-blocked","blocked":true}"#));
    let mut request = request(PresentedCredential::Text(secret(LONG_KEY)));
    request.end_user_params = EndUserParams {
        end_user_id: Some("eu".to_owned()),
        end_user_tpm_limit: None,
        end_user_rpm_limit: None,
        end_user_tpd_limit: None,
        end_user_max_budget: None,
        end_user_model_max_budget: None,
        allowed_model_region: None,
    };
    let error = Box::pin(harness.run(request))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Key is blocked. Update via `/key/unblock` if you're an admin."
    );
    assert!(harness.validation.log.events().is_empty());
}

#[tokio::test]
async fn native_invalid_token_omits_hash() {
    let harness = MasterHarness::text_master();
    harness.resolver.fails(proxy_failure(
        ProxyErrorTypes::TokenNotFoundInDb,
        ExceptionCode::Status(401),
    ));
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret(LONG_KEY)))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Proxy { exception, .. } = error else {
        panic!("the lookup failure is a ProxyException");
    };
    assert!(!exception.message.contains(&hash_token(LONG_KEY)));
    assert!(!exception.message.contains("Key Hash"));
    assert!(exception.message.contains("sk-...1234"));
}

#[tokio::test]
async fn native_invalid_prefix_names_betterlite() {
    let harness = MasterHarness::text_master();
    let error = Box::pin(harness.run(request(PresentedCredential::Text(secret("abcdefgh")))))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err();
    let AuthFailure::Http { detail, .. } = error else {
        panic!("a key without the prefix is an HTTPException");
    };
    assert!(detail.starts_with("betterlite Virtual Key expected."));
    assert!(!detail.contains("LiteLLM Virtual Key expected"));
}

#[tokio::test]
async fn supplied_expired_token_keeps_presented_mask() {
    let harness = MasterHarness::text_master();
    let mut supplied = request(PresentedCredential::Text(secret(LONG_KEY)));
    supplied.resolved_token = Some(key(
        r#"{"token":"sk-cached","expires":"2020-01-01T00:00:00Z"}"#,
    ));
    let AuthFailure::Proxy { exception, .. } = Box::pin(harness.run(supplied))
        .await
        .map_err(|failure| *failure.source)
        .unwrap_err()
    else {
        panic!("a supplied expired token still returns the expiry failure");
    };
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.param.as_deref(), Some("sk-...1234"));
    assert!(harness.resolver.hashed().is_empty());
}

#[tokio::test]
async fn failure_keeps_resolved_overlay() {
    let harness = MasterHarness::text_master();
    harness
        .resolver
        .returns(key(r#"{"token":"sk-blocked","blocked":true}"#));
    let mut input = request(PresentedCredential::Text(secret(LONG_KEY)));
    input.end_user_params.end_user_id = Some("current-user".to_owned());
    let validation = harness.validation.deps(harness.options);
    let deps = MasterDatabaseDependencies {
        master_key: &harness.master,
        enable_jwt_auth: false,
        resolver: &harness.resolver,
        cache: &harness.cache,
        validation: &validation,
    };
    let failed = Box::pin(resolve_with_state(&deps, input))
        .await
        .unwrap_err();
    assert_eq!(
        failed.identity.unwrap().view.end_user_id.as_deref(),
        Some("current-user")
    );
    assert_eq!(
        failed.source.to_string(),
        "Key is blocked. Update via `/key/unblock` if you're an admin."
    );
    assert_eq!(harness.resolver.hashed().len(), 1_usize);
}

// the master branch writes the stable alias into the token field, which is how the server recognizes a master record
#[test]
fn master_alias_marks_the_master_record() {
    assert!(is_master_record(&key(
        r#"{"token":"litellm_proxy_master_key"}"#
    )));
    assert!(!is_master_record(&key(r#"{"token":"sk-user"}"#)));
    assert!(!is_master_record(&key("{}")));
}

fn rendered_outcome(request_data: JsonObject) -> String {
    let outcome = MasterOutcome {
        token: key("{}"),
        request_data,
    };
    format!("{outcome:?}")
}

#[test]
fn master_outcome_debug_lists_only_top_level_keys() {
    let body = JsonObject::from([(
        "api_key".to_owned(),
        Json::Text("private-top-level-key".to_owned()),
    )]);
    let rendered = rendered_outcome(body);
    assert!(rendered.contains("MasterOutcome"));
    assert!(rendered.contains("token"));
    assert!(rendered.contains("request_data"));
    assert!(rendered.contains("api_key"));
    assert!(!rendered.contains("private-top-level-key"));
}

#[test]
fn master_outcome_debug_hides_nested_metadata_credentials() {
    let nested = JsonObject::from([(
        "metadata[langsmith_api_key]".to_owned(),
        Json::Text("private-nested-key".to_owned()),
    )]);
    let body = JsonObject::from([("extra_body".to_owned(), Json::Object(nested))]);
    let rendered = rendered_outcome(body);
    assert!(rendered.contains("extra_body"));
    assert!(!rendered.contains("private-nested-key"));
}

#[test]
fn master_outcome_debug_hides_duplicate_metadata_credentials() {
    let duplicate = r#"{"metadata":{"langsmith_api_key":"private-duplicate-key"},"metadata":{}}"#;
    let body = JsonObject::from([("extra_body".to_owned(), Json::Text(duplicate.to_owned()))]);
    let rendered = rendered_outcome(body);
    assert!(rendered.contains("extra_body"));
    assert!(!rendered.contains("private-duplicate-key"));
}

mod failure_state;
