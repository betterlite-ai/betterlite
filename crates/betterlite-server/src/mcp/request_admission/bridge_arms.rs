use std::collections::BTreeMap;
use std::error::Error;

use betterlite_auth::admitted_user::{TeamLimits, UserReads};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::bridge_credentials::{
    BridgeEnvelopeResult, is_bridge_envelope_shaped, resolve_bridge_envelope,
};
use betterlite_mcp::envelope::{EnvelopeIdentity, models::SubjectType};
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};

use super::{
    ArmContext, BridgeSelection, ExplicitCredential, KeyAuthenticator, NO_ROUTABLE_NAME,
    PerServerHeaders, RequestAdmission, RequestAdmissionError, auth_failure_is_401,
    required_master_key,
};
use crate::mcp::admission_fallback::challenge::bridge_invalid_token_challenge;
// ast-grep-ignore: no-long-names - B4679's matcher, named by the task
use crate::mcp::live_admission::envelope_match::explicit_credential_matches_envelope as credential_matches_envelope;
use crate::mcp::live_admission::live_policy::map_gate_failure;
use crate::mcp::live_admission::{AdmissionGates, AdmittedKeyStore};

mod tests;

#[derive(Debug)]
pub struct AdmittedEnvelope {
    pub identity: EnvelopeIdentity,
    pub upstream_authorization: SecretString,
}

impl<A, K, G, U, T> RequestAdmission<A, K, G, U, T>
where
    A: KeyAuthenticator,
    K: AdmittedKeyStore,
    G: AdmissionGates,
    U: UserReads,
    T: TeamLimits,
{
    // _open_dcr_bridge_envelope: master_key, the pre-DB gates, then the sealed envelope
    pub async fn open_envelope(
        &self,
        ctx: &ArmContext<'_>,
        server: &MCPServer,
        requested_name: &str,
        authorization_value: &str,
    ) -> Result<AdmittedEnvelope, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        let master_key = required_master_key(&self.settings)?;
        self.live
            .gates
            .pre_db_read_checks(&ctx.admission)
            .await
            .map_err(|failure| RequestAdmissionError::Live(map_gate_failure(failure)))?;
        let keys = self
            .derived_keys
            .envelope(master_key)
            .await
            .map_err(|error| RequestAdmissionError::Http {
                status: 500,
                detail: JsonValue::String(error.to_string()),
            })?;
        match resolve_bridge_envelope(
            authorization_value,
            &keys,
            self.live.store.now(),
            &server.fields.server_id,
        ) {
            BridgeEnvelopeResult::BridgeEnvelopeAdmitted {
                identity,
                upstream_authorization,
            } => Ok(AdmittedEnvelope {
                identity,
                upstream_authorization,
            }),
            BridgeEnvelopeResult::BridgeEnvelopeInvalid
            | BridgeEnvelopeResult::NotBridgeEnvelope => Err(bridge_challenge(ctx, requested_name)),
        }
    }

    // _admit_dcr_bridge_delegate: reload the sealed subject, police it, then inject its upstream token
    pub async fn admit_delegate(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
    ) -> Result<(UserAPIKeyAuth, PerServerHeaders), RequestAdmissionError<K::KeyFault, G::Rejection>>
    {
        let opened = self
            .open_envelope(
                ctx,
                &target.server,
                &target.requested_name,
                authorization_value,
            )
            .await?;
        let AdmittedEnvelope {
            identity,
            upstream_authorization,
        } = opened;
        require_routable_name(&target.server)?;
        let mut admitted = self.reload_principal(&identity).await?;
        self.live
            .enforce_live_policy(&mut admitted, &ctx.admission)
            .await?;
        let injected = inject(&target.server, &ctx.server_headers, &upstream_authorization)?;
        Ok((admitted, injected))
    }

    // _admit_dcr_bridge_dual_credential: the envelope must name the authenticated explicit key
    pub async fn admit_dual_credential(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
        explicit: ExplicitCredential,
    ) -> Result<(UserAPIKeyAuth, PerServerHeaders), RequestAdmissionError<K::KeyFault, G::Rejection>>
    {
        let opened = self
            .open_envelope(
                ctx,
                &target.server,
                &target.requested_name,
                authorization_value,
            )
            .await?;
        let AdmittedEnvelope {
            identity,
            upstream_authorization,
        } = opened;
        if !credential_matches_envelope(&explicit.auth, &explicit.token, &identity) {
            return Err(RequestAdmissionError::Http {
                status: 403,
                detail: serde_json::json!({"error": "oauth_principal_mismatch"}),
            });
        }
        Ok((
            explicit.auth,
            inject(&target.server, &ctx.server_headers, &upstream_authorization)?,
        ))
    }

    // _admit_dcr_bridge_authorization: an envelope delegates, anything else is a LiteLLM credential
    pub async fn admit_authorization(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
    ) -> Result<(UserAPIKeyAuth, PerServerHeaders), RequestAdmissionError<K::KeyFault, G::Rejection>>
    {
        if is_bridge_envelope_shaped(authorization_value) {
            return self.admit_delegate(ctx, target, authorization_value).await;
        }
        match self
            .authenticator
            .authenticate(ctx.litellm_api_key.expose_secret(), &ctx.admission)
            .await
        {
            Ok(auth) => Ok((auth, ctx.server_headers.clone())),
            Err(failure) if auth_failure_is_401(&failure) => {
                Err(bridge_challenge(ctx, &target.requested_name))
            }
            Err(failure) => Err(RequestAdmissionError::Auth(failure)),
        }
    }

    // _reload_admitted_principal: the sealed subject type picks the live record to reload
    pub async fn reload_principal(
        &self,
        identity: &EnvelopeIdentity,
    ) -> Result<UserAPIKeyAuth, RequestAdmissionError<K::KeyFault, G::Rejection>> {
        match identity.subject_type {
            SubjectType::KeyHash => Ok(self
                .live
                .reload_admitted_key(&identity.subject, false)
                .await?),
            SubjectType::UserId => Ok(self.users.reload(&identity.subject, false).await?),
        }
    }
}

// _dcr_bridge_invalid_token_challenge for the arm whose envelope did not open
fn bridge_challenge<K, G>(ctx: &ArmContext<'_>, requested_name: &str) -> RequestAdmissionError<K, G>
where
    K: Error + 'static,
    G: Error + 'static,
{
    RequestAdmissionError::Challenge(bridge_invalid_token_challenge(
        &ctx.challenge,
        requested_name,
    ))
}

// LiteLLM's server.alias or server.server_name; egress tries the alias first, so the injection does too
fn routable_name(server: &MCPServer) -> Option<&str> {
    server
        .fields
        .alias
        .as_deref()
        .filter(|alias| !alias.is_empty())
        .or_else(|| {
            server
                .fields
                .server_name
                .as_deref()
                .filter(|name| !name.is_empty())
        })
}

// The delegate checks the name before it reloads, and keeps LiteLLM's own 500 text
fn require_routable_name<K, G>(server: &MCPServer) -> Result<(), RequestAdmissionError<K, G>>
where
    K: Error + 'static,
    G: Error + 'static,
{
    let Some(_name) = routable_name(server) else {
        return Err(RequestAdmissionError::Http {
            status: 500,
            detail: JsonValue::String(NO_ROUTABLE_NAME.to_owned()),
        });
    };
    Ok(())
}

// The sealed upstream token laid over the caller's per-server headers under the routable name
pub fn inject<K, G>(
    server: &MCPServer,
    headers: &PerServerHeaders,
    secret: &SecretString,
) -> Result<PerServerHeaders, RequestAdmissionError<K, G>>
where
    K: Error + 'static,
    G: Error + 'static,
{
    let Some(header) = routable_name(server) else {
        return Err(RequestAdmissionError::Http {
            status: 500,
            detail: JsonValue::String(NO_ROUTABLE_NAME.to_owned()),
        });
    };
    let mut merged = headers.clone();
    merged.insert(
        header.to_owned(),
        BTreeMap::from([(
            "Authorization".to_owned(),
            secret.expose_secret().to_owned(),
        )]),
    );
    Ok(merged)
}
