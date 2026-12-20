use std::collections::BTreeMap;
use std::error::Error;

use betterlite_auth::admitted_user::{TeamLimits, UserReads};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::bridge_credentials::is_bridge_envelope_shaped;
use betterlite_mcp::request_headers::client_headers::{
    AUTHORIZATION_HEADER, parse_mcp_servers_header,
};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::session_credentials::is_session_bearer_shaped;
use secrecy::ExposeSecret as _;

use super::bridge_arms::BridgeArms as _;
use super::gateway_session::{GateStatus, GatewaySessionArm as _};
use super::{
    Admitted, ArmContext, AuthFailure, BridgeSelection, ExplicitCredential, KeyAuthenticator,
    McpRequest, PerServerHeaders, RequestAdmission, RequestAdmissionError, auth_failure_is_401,
    parse_headers, presented_token, scrub,
};
use crate::mcp::admission_fallback::challenge::{McpAuthHeaders, has_client_supplied_mcp_auth};
use crate::mcp::admission_fallback::fallback::{
    FallbackError, FallbackFlags, admission_failure_fallback,
};
use crate::mcp::admission_fallback::targets::{
    TargetQuery, is_true_passthrough, single_bridge_target,
};
use crate::mcp::live_admission::{AdmissionGates, AdmittedKeyStore};

mod tests;

const WELL_KNOWN_PREFIX: &str = "/.well-known/";

impl<A, K, G, U, T> RequestAdmission<A, K, G, U, T>
where
    A: KeyAuthenticator,
    K: AdmittedKeyStore,
    G: AdmissionGates,
    G::Rejection: GateStatus,
    U: UserReads,
    T: TeamLimits,
{
    // MCPRequestHandler.process_mcp_request: parse, pick the first arm that matches, then scrub
    pub async fn admit_mcp_request(
        &self,
        req: McpRequest<'_>,
    ) -> Result<Admitted, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        let raw = RawHeaders::from_pairs(req.headers)?;
        let parsed = parse_headers(&raw, &self.settings.client_side_auth_header_name);
        let ctx = ArmContext {
            admission: req.admission,
            challenge: req.challenge,
            route: req.route,
            client_ip: req.client_ip,
            registry: req.registry,
            mcp_servers: parse_mcp_servers_header(&raw),
            litellm_api_key: parsed.litellm_api_key,
            explicit_key: parsed.explicit_key,
            mcp_auth_header: parsed.mcp_auth_header,
            server_headers: parsed.server_headers,
            oauth2_headers: parsed.oauth2_headers,
            raw_headers: parsed.raw_headers,
        };
        let AuthAndHeaders {
            auth,
            server_headers,
        } = self.choose_arm(&ctx).await?;
        Ok(scrub(ctx, auth, server_headers))
    }

    async fn choose_arm(
        &self,
        ctx: &ArmContext<'_>,
    ) -> Result<AuthAndHeaders, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        if ctx.route.starts_with(WELL_KNOWN_PREFIX) {
            let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
                .map_err(RequestAdmissionError::Anonymous)?;
            return Ok(AuthAndHeaders {
                auth,
                server_headers: ctx.server_headers.clone(),
            });
        }
        let selection = target_selection(ctx).await;
        if ctx.explicit_key {
            return self.explicit_arms(ctx, &selection).await;
        }
        if let Some(answer) = self.target_arms(ctx, &selection).await? {
            return Ok(answer);
        }
        self.bearer_arms(ctx).await
    }

    // arms 2 and 3: an explicit x-litellm-api-key always authenticates, envelope or not
    async fn explicit_arms(
        &self,
        ctx: &ArmContext<'_>,
        selection: &TargetSelection,
    ) -> Result<AuthAndHeaders, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        let token = presented_token(ctx.litellm_api_key.expose_secret());
        let api_key = format!("Bearer {token}");
        let auth = self
            .authenticator
            .authenticate(&api_key, &ctx.admission)
            .await
            .map_err(RequestAdmissionError::Auth)?;
        let authorization = ctx
            .oauth2_headers
            .get(AUTHORIZATION_HEADER)
            .map(String::as_str);
        if let Some(target) = &selection.bridge
            && let Some(value) = authorization
            && is_bridge_envelope_shaped(value)
        {
            let (dual_auth, server_headers) = self
                .admit_dual_credential(ctx, target, value, ExplicitCredential { auth, token })
                .await?;
            return Ok(AuthAndHeaders {
                auth: dual_auth,
                server_headers,
            });
        }
        Ok(AuthAndHeaders {
            auth,
            server_headers: ctx.server_headers.clone(),
        })
    }

    // arms 4 and 5: a credential-free passthrough or bridge target, then the sealed bridge bearer
    async fn target_arms(
        &self,
        ctx: &ArmContext<'_>,
        selection: &TargetSelection,
    ) -> Result<Option<AuthAndHeaders>, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        if target_is_anonymous(ctx, selection) {
            let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
                .map_err(RequestAdmissionError::Anonymous)?;
            return Ok(Some(AuthAndHeaders {
                auth,
                server_headers: ctx.server_headers.clone(),
            }));
        }
        let Some(target) = &selection.bridge else {
            return Ok(None);
        };
        let Some(value) = ctx.oauth2_headers.get(AUTHORIZATION_HEADER) else {
            return Ok(None);
        };
        let (auth, server_headers) = self.admit_authorization(ctx, target, value).await?;
        Ok(Some(AuthAndHeaders {
            auth,
            server_headers,
        }))
    }

    // arms 6 to 8: the gateway session bearer, then oauth2 and plain keys with the fallback
    async fn bearer_arms(
        &self,
        ctx: &ArmContext<'_>,
    ) -> Result<AuthAndHeaders, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        if let Some(value) = ctx.oauth2_headers.get(AUTHORIZATION_HEADER)
            && is_session_bearer_shaped(value)
        {
            let auth = self.admit_gateway_session(ctx, value).await?;
            return Ok(AuthAndHeaders {
                auth,
                server_headers: ctx.server_headers.clone(),
            });
        }
        let bearer_presented = !ctx.oauth2_headers.is_empty();
        let auth = self.authenticate_or_fallback(ctx, bearer_presented).await?;
        Ok(AuthAndHeaders {
            auth,
            server_headers: ctx.server_headers.clone(),
        })
    }

    async fn authenticate_or_fallback(
        &self,
        ctx: &ArmContext<'_>,
        bearer_presented: bool,
    ) -> Result<UserAPIKeyAuth, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        let failure = match self
            .authenticator
            .authenticate(ctx.litellm_api_key.expose_secret(), &ctx.admission)
            .await
        {
            Ok(auth) => return Ok(auth),
            Err(failure) => failure,
        };
        if matches!(&failure, AuthFailure::Unclassified(_)) {
            return Err(RequestAdmissionError::Auth(failure));
        }
        fallback_outcome(ctx, failure, bearer_presented).await
    }
}

// _admission_failure_fallback, called under the registry read lock the target lookup needs
async fn fallback_outcome<K, G>(
    ctx: &ArmContext<'_>,
    failure: AuthFailure,
    bearer_presented: bool,
) -> Result<UserAPIKeyAuth, RequestAdmissionError<K, G>>
where
    K: Error + 'static,
    G: Error + 'static,
{
    let guard = ctx.registry.read().await;
    let query = TargetQuery {
        registry: &guard,
        route: ctx.route,
        header_servers: ctx.mcp_servers.as_deref(),
        client_ip: ctx.client_ip,
    };
    let headers = McpAuthHeaders {
        mcp_auth_header: ctx.mcp_auth_header.as_deref(),
        server_headers: &ctx.server_headers,
    };
    let flags = FallbackFlags {
        error_is_401: auth_failure_is_401(&failure),
        bearer_presented,
    };
    let outcome = admission_failure_fallback(&query, &ctx.challenge, &headers, flags, failure);
    // significant_drop_tightening cannot see that the query borrows the guard through the fallback call
    drop(guard);
    match outcome {
        Ok(auth) => Ok(auth),
        Err(FallbackError::Challenge(challenge)) => {
            Err(RequestAdmissionError::Challenge(challenge))
        }
        Err(FallbackError::Original(original)) => Err(RequestAdmissionError::Auth(original)),
        Err(FallbackError::DefaultKey(error)) => Err(RequestAdmissionError::Anonymous(error)),
    }
}

// _target_servers_are_true_passthrough or a bridge target with no client-supplied credential
fn target_is_anonymous(ctx: &ArmContext<'_>, selection: &TargetSelection) -> bool {
    selection.passthrough
        || (selection.bridge.is_some()
            && ctx.oauth2_headers.is_empty()
            && !has_client_supplied_mcp_auth(ctx.mcp_auth_header.as_deref(), &ctx.server_headers))
}

// _single_dcr_bridge_delegate_target and _target_servers_are_true_passthrough in one registry read
async fn target_selection(ctx: &ArmContext<'_>) -> TargetSelection {
    let guard = ctx.registry.read().await;
    let query = TargetQuery {
        registry: &guard,
        route: ctx.route,
        header_servers: ctx.mcp_servers.as_deref(),
        client_ip: ctx.client_ip,
    };
    let selection = TargetSelection {
        passthrough: is_true_passthrough(&query),
        bridge: single_bridge_target(&query).map(|target| BridgeSelection {
            requested_name: target.requested_name,
            server: target.server.clone(),
        }),
    };
    // significant_drop_tightening cannot see that the lookups borrow the guard through the query
    drop(guard);
    selection
}

struct AuthAndHeaders {
    auth: UserAPIKeyAuth,
    server_headers: PerServerHeaders,
}

struct TargetSelection {
    passthrough: bool,
    bridge: Option<BridgeSelection>,
}
