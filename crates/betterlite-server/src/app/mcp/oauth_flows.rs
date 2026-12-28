pub mod cipher;
pub mod gateway;
pub mod request;
pub mod shared_flows;
pub mod store;
mod tests;
pub mod upstream;
pub mod users;

use crate::routes::team_create::engine::fresh_cipher;
use betterlite_config::types::Config;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::{
    gateway_authorize::reply::{FlowTokenSource, RenderConsentPage},
    gateway_dcr::single_use::SingleUseGuard,
    idp_token_exchange::{IdpTokenExchange, PrerequisiteSwitch, TokenExchangePrerequisites},
    oauth_resource::challenge::well_known_root_suffix,
    oauth_state::SealCipher,
    redirect_trust::{
        RedirectAllowlists, origins::parse_trusted_redirect_origins, shape::native_callbacks,
    },
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_guardrails::failure_hook::ports::Clock;
use betterlite_server_mcp::mcp::{
    auth_flows::{AuthFlows, RequestBase},
    dcr_flows::{DcrFlows, mint::MintState},
    oauth_root::{OauthRoot, flows_impl::OauthFlowsImpl},
};
use chrono::{DateTime, FixedOffset, Utc};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use self::{
    cipher::StoredSealCipher,
    gateway::{
        OsEntropy, RedisClaims, SlotSigner, claim_authority,
        ports::{Access, Consent, Exchange},
    },
    request::{Base, Current, Root, current},
    shared_flows::Flows,
    store::{Clients, Discovery, Tokens},
    upstream::{Faults, UpstreamOauthClient as Client},
    users::{Bridge, Proof, Users},
};
use super::core::McpCore;
use super::identity::McpIdentity;
use super::tokens::McpTokens;
use crate::state::{shared::Shared, trusted_network::Slot};

pub type ServerFlows = OauthFlowsImpl<
    Discovery,
    Client,
    Faults,
    Clients,
    DbCipher,
    Discovery,
    Users,
    Bridge<OsNonces>,
    Proof,
    Client,
    Faults,
    Tokens,
    OsEntropy,
>;
type ServerRoot = OauthRoot<
    Flows,
    SlotSigner,
    RedisClaims,
    Users,
    Users,
    IdpTokenExchange<Exchange, Access>,
    Current,
    Access,
>;

pub struct McpOauth {
    // OauthRoot::router consumes the state when B8624 mounts it.
    pub root: Mutex<Option<Root>>,
    pub flows: Flows,
    pub route_auth: Access,
    pub base: Arc<Base>,
    pub redirect_allowlists: Arc<RedirectAllowlists>,
    pub tokens: Arc<dyn FlowTokenSource>,
    pub consent_page: Arc<dyn RenderConsentPage>,
    pub token_exchange_available: bool,
    pub redis: Option<Arc<RedisCache>>,
}

impl McpOauth {
    #[must_use]
    pub fn build(
        core: &McpCore,
        identity: &McpIdentity,
        tokens: &McpTokens,
        config: &Config,
        shared: &Shared,
    ) -> Self {
        let sections = &config.sections;
        let trust = &sections.mcp_redirect_trust;
        let redirect_allowlists = Arc::new(RedirectAllowlists {
            origins: parse_trusted_redirect_origins(&trust.trusted_origins),
            native_callbacks: native_callbacks(&trust.native_redirect_uris),
        });
        let base = Arc::new(Base {
            network: Slot::new(config, shared).settings,
            proxy: core.settings.proxy_base_url.clone().unwrap_or_default(),
            scalar_root: sections.request_root_paths.server_root_path.clone(),
            current,
        });
        let dcr = registration(core, config, shared, &redirect_allowlists);
        let flows = build_flows(core, identity, tokens, dcr, Arc::<Base>::clone(&base));
        let redis = shared.redis.usage.clone().or_else(|| {
            shared
                .cache
                .redis_cache
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
        let server = build_root(&flows, &base, config, shared, redis.as_ref());
        Self {
            token_exchange_available: server.subject_tokens.inputs.0.refusal().is_none(),
            route_auth: server.route_auth.clone(),
            base: Arc::clone(&base),
            root: Mutex::new(Some(Root { server, base })),
            flows,
            redirect_allowlists,
            redis,
            tokens: Arc::new(OsEntropy),
            consent_page: Arc::new(Consent(sections.session_token_codec.cli_expiration_hours)),
        }
    }
}

fn build_root(
    flows: &Flows,
    base: &Base,
    config: &Config,
    shared: &Shared,
    redis: Option<&Arc<RedisCache>>,
) -> ServerRoot {
    let sections = &config.sections;
    let users = &flows.0.auth.users;
    let inputs = Exchange(TokenExchangePrerequisites {
        jwt_auth_enabled: PrerequisiteSwitch(sections.auth_backend_dispatch.enable_jwt_auth.0),
        has_database: PrerequisiteSwitch(shared.db.is_some()),
        maps_jwts_to_virtual_keys: PrerequisiteSwitch(sections.jwt_settings.mapping_configured()),
    });
    let access = Access {
        state: Arc::default(),
        current: base.current,
    };
    OauthRoot {
        registry: Arc::clone(&flows.0.dcr.store.registry.servers),
        master_key: config.general_settings.master_key.clone(),
        signing: sections.mcp_bearer_credentials.clone(),
        trusted_network: Arc::clone(&base.network),
        seal_cipher: Arc::clone(&flows.0.cipher),
        cipher: fresh_cipher(&config.general_settings.cipher),
        guard: SingleUseGuard::from(claim_authority(redis)),
        flows: flows.clone(),
        signer: SlotSigner {
            slot: Arc::clone(&shared.jwt_signer),
        },
        route_auth: access.clone(),
        reload_user: users.clone(),
        mint_proxy_credential: users.clone(),
        subject_tokens: IdpTokenExchange {
            inputs,
            authorizer: access,
        },
        exchange_context: base.current,
        entropy: Arc::new(OsEntropy),
        clock: Arc::clone(&flows.0.auth.clock),
        well_known_suffix: well_known_root_suffix(&base.scalar_root).to_owned(),
    }
}

type Registration = DcrFlows<Discovery, Client, Faults, Clients, DbCipher>;

fn registration(
    core: &McpCore,
    config: &Config,
    shared: &Shared,
    lists: &Arc<RedirectAllowlists>,
) -> Registration {
    let timeout = config.sections.routing_timeouts.global;
    // Both special providers use the cached HTTP handler's default unless request_timeout was explicit.
    let deadline = if timeout.explicitly_set {
        Duration::try_from_secs_f64(timeout.seconds).unwrap_or_default()
    } else {
        Duration::from_secs(600)
    };
    DcrFlows {
        join: Discovery(Arc::clone(&core.registry.slots)),
        http: Client {
            client: shared.http.clone(),
            deadline,
        },
        faults: Faults,
        store: Clients {
            registry: Arc::clone(&core.registry),
            publish: redis_config_change_publisher(shared.redis.usage.clone()),
        },
        decryptor: fresh_cipher(&config.general_settings.cipher),
        redirect_allowlists: Arc::clone(lists),
        clock: Arc::new(SystemClock),
        mint: MintState::default(),
    }
}

fn build_flows(
    core: &McpCore,
    identity: &McpIdentity,
    tokens: &McpTokens,
    dcr: Registration,
    base_url: Arc<dyn RequestBase>,
) -> Flows {
    let users = Users(identity.callers.as_ref().ok().cloned());
    let cipher: Arc<dyn SealCipher + Send + Sync> = Arc::<StoredSealCipher>::clone(&core.decryptor);
    let clock = Arc::clone(&dcr.clock);
    let auth = AuthFlows {
        join: Discovery(Arc::clone(&core.registry.slots)),
        users: users.clone(),
        bridge: Bridge {
            users,
            nonces: OsNonces,
        },
        binding: Proof {
            binding: Arc::clone(&tokens.binding),
            clock: Arc::new(move || clock.now().with_timezone(&Utc)),
        },
        form: dcr.http.clone(),
        faults: Faults,
        tokens: Tokens {
            credentials: Arc::clone(&tokens.credentials),
            caches: Arc::clone(&tokens.caches),
            clock: Arc::clone(&dcr.clock),
            publish: Arc::clone(&dcr.store.publish),
        },
        entropy: OsEntropy,
        base_url: Arc::clone(&base_url),
        cipher: Arc::clone(&cipher),
        clock: Arc::clone(&dcr.clock),
        redirect_allowlists: Arc::clone(&dcr.redirect_allowlists),
    };
    Flows(Arc::new(OauthFlowsImpl {
        dcr,
        auth,
        cipher,
        base_url,
    }))
}

struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}
