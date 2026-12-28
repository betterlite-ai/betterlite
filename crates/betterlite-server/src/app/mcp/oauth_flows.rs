pub mod cipher;
pub mod gateway;
pub mod store;
mod tests;
pub mod upstream;
pub mod users;

use crate::routes::team_create::engine::fresh_cipher;
use betterlite_config::{sections::settings::JsonValue, types::Config};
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
    server_record::MCPServer,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_guardrails::failure_hook::ports::Clock;
use betterlite_server_mcp::mcp::{
    auth_flows::{AuthFlows, RequestBase},
    dcr_flows::{DcrFlows, mint::MintState},
    oauth_root::{OauthRoot, flows_impl::OauthFlowsImpl},
    oauth_routes::ports::{
        AuthorizeArgs, EphemeralDcrClient, FlowError, FlowReply, OauthFlows, RegisterArgs,
        RequestParts, ResolveArgs, SealedCode, TokenArgs,
    },
};
use chrono::{DateTime, FixedOffset, Utc};
use http::HeaderMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use self::{
    cipher::StoredSealCipher,
    gateway::{
        OsEntropy, RedisClaims, SlotSigner, claim_authority,
        ports::{Consent, Exchange},
    },
    store::{Clients, Discovery, Tokens},
    upstream::{Base, Faults, UpstreamOauthClient as Client},
    users::{Bridge, Proof, Users},
};
use super::core::McpCore;
use super::identity::{Gateway, McpIdentity};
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
pub type Root = OauthRoot<
    Flows,
    SlotSigner,
    RedisClaims,
    Users,
    Users,
    IdpTokenExchange<Exchange, Users>,
    HeaderMap,
    Gateway,
>;

pub struct McpOauth {
    // OauthRoot::router consumes the state when B8624 mounts it.
    pub root: Mutex<Option<Root>>,
    pub flows: Flows,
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
        let flows = build_flows(core, tokens, config, shared, &redirect_allowlists);
        let redis = shared.redis.usage.clone().or_else(|| {
            shared
                .cache
                .redis_cache
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
        let root = build_root(&flows, identity, config, shared, redis.as_ref());
        Self {
            token_exchange_available: root.subject_tokens.inputs.0.refusal().is_none(),
            root: Mutex::new(Some(root)),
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
    identity: &McpIdentity,
    config: &Config,
    shared: &Shared,
    redis: Option<&Arc<RedisCache>>,
) -> Root {
    let sections = &config.sections;
    let users = &flows.0.auth.users;
    let inputs = Exchange(TokenExchangePrerequisites {
        jwt_auth_enabled: PrerequisiteSwitch(sections.auth_backend_dispatch.enable_jwt_auth.0),
        has_database: PrerequisiteSwitch(shared.db.is_some()),
        maps_jwts_to_virtual_keys: PrerequisiteSwitch(sections.jwt_settings.mapping_configured()),
    });
    let paths = &sections.request_root_paths;
    OauthRoot {
        registry: Arc::clone(&flows.0.dcr.store.registry.servers),
        master_key: config.general_settings.master_key.clone(),
        signing: sections.mcp_bearer_credentials.clone(),
        trusted_network: Slot::new(config, shared).settings,
        seal_cipher: Arc::clone(&flows.0.cipher),
        cipher: fresh_cipher(&config.general_settings.cipher),
        guard: SingleUseGuard::from(claim_authority(redis)),
        flows: flows.clone(),
        signer: SlotSigner {
            slot: Arc::clone(&shared.jwt_signer),
        },
        route_auth: identity.gateway.clone(),
        reload_user: users.clone(),
        mint_proxy_credential: users.clone(),
        subject_tokens: IdpTokenExchange {
            inputs,
            authorizer: users.clone(),
        },
        exchange_context: HeaderMap::new(),
        entropy: Arc::new(OsEntropy),
        clock: Arc::clone(&flows.0.auth.clock),
        well_known_suffix: well_known_root_suffix(&paths.server_root_path).to_owned(),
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
    tokens: &McpTokens,
    config: &Config,
    shared: &Shared,
    lists: &Arc<RedirectAllowlists>,
) -> Flows {
    let dcr = registration(core, config, shared, lists);
    let users = Users(tokens.binding.users.clone());
    let base_url: Arc<dyn RequestBase> = Arc::new(Base(
        core.settings.proxy_base_url.clone().unwrap_or_default(),
    ));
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
        redirect_allowlists: Arc::clone(lists),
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

// All three routers own their port. Share the mint cache and per-server locks across them.
#[derive(Clone)]
pub struct Flows(pub Arc<ServerFlows>);

impl OauthFlows for Flows {
    fn resolve_ephemeral_dcr_client(
        &self,
        args: ResolveArgs<'_>,
    ) -> impl Future<Output = Result<Option<EphemeralDcrClient>, FlowError>> + Send {
        self.0.resolve_ephemeral_dcr_client(args)
    }
    fn authorize_with_server(
        &self,
        args: AuthorizeArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.0.authorize_with_server(args)
    }
    fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.0.exchange_token_with_server(args)
    }
    fn register_client_with_server(
        &self,
        args: RegisterArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.0.register_client_with_server(args)
    }
    fn redeem_passthrough_code(
        &self,
        code: Option<&str>,
        server: &MCPServer,
        code_verifier: Option<&str>,
    ) -> Result<Option<SealedCode>, FlowError> {
        self.0.redeem_passthrough_code(code, server, code_verifier)
    }
    fn client_supplied_redirect_uris(&self, value: Option<&JsonValue>) -> Option<Vec<String>> {
        self.0.client_supplied_redirect_uris(value)
    }
    fn request_base_url(&self, request: &RequestParts) -> String {
        self.0.request_base_url(request)
    }
}
