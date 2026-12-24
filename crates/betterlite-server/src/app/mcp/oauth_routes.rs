pub mod byok;
pub mod facts;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_auth::oauth_tokens::transport::TOKEN_INFO_TIMEOUT;
use betterlite_mcp::idp_token_exchange::{PrerequisiteSwitch, TokenExchangePrerequisites};
use betterlite_mcp::oauth_resource::challenge::well_known_root_suffix;
use betterlite_server_mcp::mcp::oauth_protected::ProtectedRoot;
use betterlite_server_mcp::mcp::oauth_protected::documents::merge_issuers;
use tokio::time::Instant;

use self::facts::{ConfiguredGateway, OriginFacts};
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::app::mcp::state::McpState;
use crate::state::ServerState;

// LiteLLM installs mcp_byok_oauth before mcp_discoverable, so the BYOK router merges first and keeps the bare authorization-server path
pub fn router(mcp: &McpState, state: &Arc<ServerState>) -> Router {
    // well_known_root_suffix is read once, so the BYOK and the protected-resource paths agree
    let suffix = well_known_root_suffix(&state.config.sections.request_root_paths.server_root_path);
    let byok = byok::router(mcp, state, suffix);
    byok.merge(protected_root(mcp, state, suffix).router())
}

fn protected_root(
    mcp: &McpState,
    state: &Arc<ServerState>,
    suffix: &str,
) -> ProtectedRoot<UpstreamOauthClient, OriginFacts, ConfiguredGateway> {
    let sections = &state.config.sections;
    let configured: Vec<Option<String>> = sections
        .jwt_settings
        .routing
        .issuers
        .iter()
        .flatten()
        .map(|issuer| Some(issuer.issuer.clone()))
        .collect();
    ProtectedRoot {
        registry: Arc::clone(&mcp.core.registry.servers),
        cache: mcp.core.registry.oauth_metadata.clone(),
        // the Oauth2Check client's default timeout, the one the token info call runs under too
        upstream: UpstreamOauthClient {
            client: state.shared.http.clone(),
            deadline: TOKEN_INFO_TIMEOUT,
        },
        request: OriginFacts {
            network: Arc::clone(&state.trusted_network.settings),
        },
        gateway: ConfiguredGateway {
            jwt_issuers: merge_issuers(mcp.core.settings.jwt_issuer.as_deref(), &configured),
            token_exchange: TokenExchangePrerequisites {
                jwt_auth_enabled: PrerequisiteSwitch(
                    sections.auth_backend_dispatch.enable_jwt_auth.0,
                ),
                has_database: PrerequisiteSwitch(state.shared.db.is_some()),
                maps_jwts_to_virtual_keys: PrerequisiteSwitch(
                    sections.jwt_settings.mapping_configured(),
                ),
            },
        },
        well_known_suffix: suffix.to_owned(),
        clock: Instant::now,
    }
}
