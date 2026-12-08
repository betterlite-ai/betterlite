use betterlite_config::sections::jwt_settings::Settings;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::jwt_key_mapping_cache_key;
use crate::master_database_auth::ports::MasterKeyResolver;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::super::pending::PendingAutoRegister;
use super::super::ports::{RegistrationIdentity, Resolution};
use super::super::register::auto_register_jwt_mapping;
use super::postgres::{Pg, PgIdentity, PgKeyCreator, PgMappingWrite, SCHEMA, hash_of};
use super::support::{
    CapturedLogs, Events, TestCache, TestIdentity, capture_logs, exposed, key, lookup_deps,
    recorded, registration_deps,
};
use super::{cache_key, resolve_with};

const VERIFICATION_COUNT: &str = r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken""#;
const MAPPING_COUNT: &str = r#"SELECT count(*)::bigint FROM "LiteLLM_JWTKeyMapping""#;
const SCOPED_CLAIMS: &str = r#"{"role":"admin","_litellm_jwt_issuer":"https://idp"}"#;
const OTHER_CLAIMS: &str = r#"{"role":"admin","_litellm_jwt_issuer":"https://other"}"#;
const PINNED_MAPPINGS: &str = r#"INSERT INTO "LiteLLM_JWTKeyMapping"
   (id, token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active, created_by, updated_by)
   VALUES
   ('scoped', 'hash-scoped', 'https://idp', 'role', 'admin', true, 'seed', 'seed'),
   ('global', 'hash-global', '', 'role', 'admin', true, 'seed', 'seed'),
   ('inactive', 'hash-inactive', 'https://other', 'role', 'admin', false, 'seed', 'seed')"#;
const PINNED_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, team_id, org_id)
   VALUES ('hash-scoped', 'user-1', 'team-1', 'org-1')"#;
const BLOCKING_TRIGGER: &str = r#"CREATE FUNCTION reject_blocked_mapping() RETURNS trigger AS $$
   BEGIN
       IF NEW.jwt_claim_value = 'blocked' THEN
           RAISE EXCEPTION 'mapping write refused';
       END IF;
       RETURN NEW;
   END
   $$ LANGUAGE plpgsql;
   CREATE TRIGGER reject_blocked BEFORE INSERT ON "LiteLLM_JWTKeyMapping"
   FOR EACH ROW EXECUTE FUNCTION reject_blocked_mapping();"#;
const DROP_BLOCKING_TRIGGER: &str = r#"DROP TRIGGER reject_blocked ON "LiteLLM_JWTKeyMapping";
   DROP FUNCTION reject_blocked_mapping();"#;
const RACE_WINNER_SEED: &str = r#"INSERT INTO "LiteLLM_JWTKeyMapping"
   (id, token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active, created_by, updated_by)
   VALUES ('race-winner', 'hash-race-winner', 'https://idp', 'role', 'race', true, 'seed', 'seed');
   INSERT INTO "LiteLLM_VerificationToken" (token, user_id, team_id, org_id)
   VALUES ('hash-race-winner', 'user-1', 'team-1', 'org-1');"#;
const KEEP_WINNER_SEED: &str = r#"INSERT INTO "LiteLLM_JWTKeyMapping"
   (id, token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active, created_by, updated_by)
   VALUES ('keep-winner', 'hash-keep-winner', 'https://idp', 'role', 'keep', true, 'seed', 'seed');
   INSERT INTO "LiteLLM_VerificationToken" (token, user_id, team_id, org_id)
   VALUES ('hash-keep-winner', 'user-1', 'team-1', 'org-1');"#;
const DROP_HOLD_ORPHAN: &str = r#"DROP TRIGGER hold_orphan ON "LiteLLM_VerificationToken";
   DROP FUNCTION hold_orphan();"#;

// one Postgres database and the run's cache and event log, with the statements each pinned case replays against it
struct Stage<'stage> {
    pg: &'stage Pg,
    settings: &'stage Settings,
    events: &'stage Events,
    cache: &'stage TestCache,
}
impl Stage<'_> {
    async fn resolve(&self, claims: &str, hash: &str) -> String {
        let source = self.pg.source();
        let identity = TestIdentity::with_key(self.events, hash, key(hash, None, None));
        let deps = lookup_deps(self.settings, Some(&source), self.cache, &identity);
        let Resolution::Key(mapped) = resolve_with(claims, &deps).await.unwrap() else {
            panic!("a pinned row resolves to its key");
        };
        exposed(mapped.view.token.token.as_ref())
    }
    async fn register(
        &self,
        identity: &dyn MasterKeyResolver,
        claim: &str,
        plaintext: &str,
    ) -> Result<Box<UserAPIKeyAuth>, Box<AuthFailure>> {
        let source = self.pg.source();
        let keys = PgKeyCreator {
            pool: self.pg.pool.clone(),
            plaintext: plaintext.to_owned(),
        };
        let mappings = PgMappingWrite {
            pool: self.pg.pool.clone(),
        };
        let lookup = lookup_deps(self.settings, Some(&source), self.cache, identity);
        let deps = registration_deps(&lookup, &keys, &mappings);
        auto_register_jwt_mapping(&pending_for(claim), &RegistrationIdentity::default(), &deps)
            .await
    }
    async fn assert_pinned_rows(&self) {
        let scoped = self.resolve(SCOPED_CLAIMS, "hash-scoped").await;
        let global = self.resolve(OTHER_CLAIMS, "hash-global").await;
        let cached = self.resolve(OTHER_CLAIMS, "hash-global").await;
        assert_eq!(
            [scoped, global, cached],
            ["hash-scoped", "hash-global", "hash-global"]
        );
        assert_eq!(recorded(self.events), pinned_rows_events());
        assert_eq!(self.pg.mapping_rows().await, pinned_mapping_rows());
        assert_eq!(self.pg.count(VERIFICATION_COUNT).await, 1);
    }
    async fn blocked_mapping_leaves_its_key(&self) {
        self.pg.execute(BLOCKING_TRIGGER).await;
        let identity = PgIdentity {
            key: key("hash-blocked-winner", None, None),
        };
        let failure = self
            .register(&identity, "blocked", "sk-blocked")
            .await
            .unwrap_err();
        let AuthFailure::Other { message, param } = *failure else {
            panic!("a rejected mapping insert is an auth error");
        };
        assert_eq!(param, None);
        assert!(
            message.contains("mapping write refused"),
            "the database error text survives: {message}"
        );
        let blocked_hash = hash_of("sk-blocked");
        assert_eq!(
            self.pg.count(&key_count(&blocked_hash)).await,
            1,
            "the key created before the mapping failure stays behind"
        );
        assert_eq!(self.pg.count(MAPPING_COUNT).await, 0);
        assert!(recorded(self.events).is_empty());
        self.pg.execute(DROP_BLOCKING_TRIGGER).await;
    }
    async fn race_winner_displaces_the_orphan(&self) {
        self.pg.execute(RACE_WINNER_SEED).await;
        let identity = PgIdentity {
            key: key("hash-race-winner", None, None),
        };
        let registered = self
            .register(&identity, "race", "sk-race-orphan")
            .await
            .unwrap();
        assert_eq!(
            exposed(registered.view.token.token.as_ref()),
            "hash-race-winner"
        );
        let race_orphan = hash_of("sk-race-orphan");
        assert_eq!(
            self.pg.count(&key_count(&race_orphan)).await,
            0,
            "the losing key's row is deleted"
        );
        assert_eq!(
            self.pg.count(VERIFICATION_COUNT).await,
            2,
            "the blocked key and the winner stay, the orphan is gone"
        );
        assert_eq!(
            recorded(self.events),
            vec![format!(
                "cache set {} hash-race-winner ttl 300",
                pending_for("race").cache_key
            )]
        );
    }
    async fn failed_cleanup_keeps_the_orphan(&self) {
        self.pg.execute(KEEP_WINNER_SEED).await;
        let keep_orphan = hash_of("sk-keep-orphan");
        self.pg.execute(&hold_orphan_sql(&keep_orphan)).await;
        let identity = PgIdentity {
            key: key("hash-keep-winner", None, None),
        };
        let (logs, _guard) = capture_logs();
        let registered = self
            .register(&identity, "keep", "sk-keep-orphan")
            .await
            .unwrap();
        assert_eq!(
            exposed(registered.view.token.token.as_ref()),
            "hash-keep-winner"
        );
        assert_eq!(
            self.pg.count(&key_count(&keep_orphan)).await,
            1,
            "a failed cleanup leaves the orphaned key row rather than failing the request"
        );
        assert_single_orphan_warning(&logs);
        assert_cleanup_events(self.events);
        self.pg.execute(DROP_HOLD_ORPHAN).await;
    }
}
pub(super) async fn pinned_rows(pg: &Pg, settings: &Settings, events: &Events, cache: &TestCache) {
    Stage {
        pg,
        settings,
        events,
        cache,
    }
    .assert_pinned_rows()
    .await;
}
pub(super) async fn failure_effects(
    pg: &Pg,
    settings: &Settings,
    events: &Events,
    cache: &TestCache,
) {
    let stage = Stage {
        pg,
        settings,
        events,
        cache,
    };
    stage.blocked_mapping_leaves_its_key().await;
    stage.race_winner_displaces_the_orphan().await;
    stage.failed_cleanup_keeps_the_orphan().await;
}
pub(super) fn pinned_rows_schema() -> Vec<String> {
    vec![
        SCHEMA.to_owned(),
        PINNED_MAPPINGS.to_owned(),
        PINNED_KEY.to_owned(),
    ]
}
fn pinned_rows_events() -> Vec<String> {
    let scoped = cache_key(Some("https://idp"));
    let other = jwt_key_mapping_cache_key("role", "admin", Some("https://other"));
    let global = cache_key(None);
    vec![
        format!("cache get {scoped}"),
        "mapping find role admin issuer=https://idp active=true".to_owned(),
        format!("cache set {scoped} hash-scoped ttl 300"),
        "identity resolve hash-scoped".to_owned(),
        format!("cache get {other}"),
        "mapping find role admin issuer=https://other active=true".to_owned(),
        format!("cache get {global}"),
        "mapping find role admin issuer= active=true".to_owned(),
        format!("cache set {global} hash-global ttl 300"),
        "identity resolve hash-global".to_owned(),
        format!("cache get {other}"),
        "mapping find role admin issuer=https://other active=true".to_owned(),
        format!("cache get {global}"),
        "identity resolve hash-global".to_owned(),
    ]
}
fn pinned_mapping_rows() -> Vec<(String, String, String, String, bool)> {
    vec![
        (
            "hash-global".to_owned(),
            String::new(),
            "role".to_owned(),
            "admin".to_owned(),
            true,
        ),
        (
            "hash-inactive".to_owned(),
            "https://other".to_owned(),
            "role".to_owned(),
            "admin".to_owned(),
            false,
        ),
        (
            "hash-scoped".to_owned(),
            "https://idp".to_owned(),
            "role".to_owned(),
            "admin".to_owned(),
            true,
        ),
    ]
}
fn pending_for(claim_value: &str) -> PendingAutoRegister {
    PendingAutoRegister {
        claim_field: "role".to_owned(),
        claim_value: claim_value.to_owned(),
        cache_key: jwt_key_mapping_cache_key("role", claim_value, Some("https://idp")),
        jwt_issuer: Some("https://idp".to_owned()),
    }
}
fn key_count(hash: &str) -> String {
    format!(r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken" WHERE token = '{hash}'"#)
}
fn hold_orphan_sql(orphan_hash: &str) -> String {
    format!(
        r#"CREATE FUNCTION hold_orphan() RETURNS trigger AS $$
           BEGIN
               IF OLD.token = '{orphan_hash}' THEN
                   RAISE EXCEPTION 'delete refused';
               END IF;
               RETURN OLD;
           END
           $$ LANGUAGE plpgsql;
           CREATE TRIGGER hold_orphan BEFORE DELETE ON "LiteLLM_VerificationToken"
           FOR EACH ROW EXECUTE FUNCTION hold_orphan();"#
    )
}
fn assert_cleanup_events(events: &Events) {
    assert_eq!(
        recorded(events),
        vec![
            format!(
                "cache set {} hash-race-winner ttl 300",
                pending_for("race").cache_key
            ),
            format!(
                "cache set {} hash-keep-winner ttl 300",
                pending_for("keep").cache_key
            ),
        ]
    );
}
fn assert_single_orphan_warning(logs: &CapturedLogs) {
    assert_eq!(
        logs.warnings(),
        vec![
            "WARN betterlite_auth::jwt_key_resolution::register JWT Key Mapping (auto_register): failed to delete orphaned key after race: delete refused".to_owned(),
        ]
    );
}
