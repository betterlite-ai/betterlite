use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::request::BillingHeader;
use betterlite_anthropic::stream_state::state::{IdSource, UuidV4};
use betterlite_core::api::anthropic_beta_config::matrix::BetaMatrix;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_prompts::anthropic_invokes::file_blocks::RemoteFileBlocks;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use chrono::Utc;

use crate::anthropic_dispatch::gateway::files;
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::anthropic_dispatch::native::legacy::Legacy;
use crate::anthropic_dispatch::native::preparation::Preparation;
use crate::anthropic_dispatch::native::{Native, Runtime};
use crate::prepared::deployment::Deployment;

type Media = Fetcher<SystemResolver>;
type Files<'fetch> = files::Files<'fetch, Media>;
type Blocks<'fetch> = RemoteFileBlocks<'fetch, Files<'fetch>>;
pub(crate) type Handler<'call> = Native<
    'call,
    ProxiedClient,
    NoDynamicMetadata,
    NoHfConfig,
    Files<'call>,
    Blocks<'call>,
    fn() -> String,
>;

// The borrows one call's handler holds; settings is a borrow so a call can hand over a copy of its own.
pub(crate) struct Deps<'call> {
    pub(crate) runtime: &'call AnthropicRuntime,
    pub(crate) settings: &'call AnthropicSettings,
    pub(crate) deployment: &'call Deployment,
    pub(crate) client: &'call ProxiedClient,
    pub(crate) matrix: &'call BetaMatrix,
    pub(crate) capabilities: CapabilityEnvironment<'call, NoDynamicMetadata, NoHfConfig>,
    pub(crate) catalogs: CatalogSources<'call>,
    pub(crate) media: &'call Files<'call>,
    pub(crate) blocks: &'call Blocks<'call>,
    pub(crate) effort_used: bool,
}

impl<'call> From<Deps<'call>> for Handler<'call> {
    fn from(deps: Deps<'call>) -> Self {
        let ids: &dyn IdSource = &UuidV4;
        Self {
            runtime: Runtime {
                pooled: deps.client,
                settings: deps.settings,
                matrix: deps.matrix,
                stream_logger: &deps.runtime.stream_logger,
                ids,
                now: Utc::now(),
                max_event_bytes: deps.runtime.max_event_bytes,
                max_error_body_bytes: deps.runtime.max_error_body_bytes,
                disable_add_prefix_to_prompt: deps
                    .runtime
                    .request_flags
                    .disable_add_prefix_to_prompt,
                effort_used: deps.effort_used,
            },
            preparation: Preparation {
                catalog: deps.capabilities.metadata.resolution.catalog,
                environment: deps.capabilities,
                catalogs: deps.catalogs,
                prompts: PromptDeps {
                    fetcher: deps.media,
                    blocks: deps.blocks,
                    new_id: &deps.runtime.new_id,
                },
                defaults: &deps.runtime.defaults,
                max_tokens: deps.runtime.max_tokens,
                billing: BillingHeader::Keep,
                modify_params: deps.runtime.request_flags.modify_params,
                drop_params: deps.deployment.global_drop_params,
            },
            legacy: Legacy {
                prompts: &deps.runtime.prompt_factory,
                defaults: &deps.runtime.legacy_defaults,
                body_limit: deps.runtime.max_error_body_bytes,
            },
        }
    }
}
