use std::collections::BTreeMap;
use std::error::Error;
use std::future::Future;

use betterlite_auth::admitted_user::{TeamLimits, UserReads};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::bridge_credentials::{
    BridgeEnvelopeResult, is_bridge_envelope_shaped, resolve_bridge_envelope,
};
use betterlite_mcp::envelope::{EnvelopeIdentity, models::SubjectType};
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;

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

// LiteLLM's _admit_dcr_bridge_dual_credential 403 detail, a typed model instead of untyped JSON
#[derive(Serialize)]
struct PrincipalMismatchDetail {
    error: &'static str,
}

type ArmCredentials = (UserAPIKeyAuth, PerServerHeaders);

type ArmError<K, G> =
    RequestAdmissionError<<K as AdmittedKeyStore>::KeyFault, <G as AdmissionGates>::Rejection>;

// The workspace denies multiple_inherent_impl, so the bridge arms are a trait on the admission
pub trait BridgeArms {
    type Store: AdmittedKeyStore;
    type Gates: AdmissionGates;

    // _open_dcr_bridge_envelope: master_key, the pre-DB gates, then the sealed envelope
    fn open_envelope(
        &self,
        ctx: &ArmContext<'_>,
        server: &MCPServer,
        requested_name: &str,
        authorization_value: &str,
    ) -> impl Future<Output = Result<AdmittedEnvelope, ArmError<Self::Store, Self::Gates>>> + Send;

    // _admit_dcr_bridge_delegate: reload the sealed subject, police it, then inject its upstream token
    fn admit_delegate(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
    ) -> impl Future<Output = Result<ArmCredentials, ArmError<Self::Store, Self::Gates>>> + Send;

    // _admit_dcr_bridge_dual_credential: the envelope must name the authenticated explicit key
    fn admit_dual_credential(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
        explicit: ExplicitCredential,
    ) -> impl Future<Output = Result<ArmCredentials, ArmError<Self::Store, Self::Gates>>> + Send;

    // _admit_dcr_bridge_authorization: an envelope delegates, anything else is a LiteLLM credential
    fn admit_authorization(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
    ) -> impl Future<Output = Result<ArmCredentials, ArmError<Self::Store, Self::Gates>>> + Send;

    // _reload_admitted_principal: the sealed subject type picks the live record to reload
    fn reload_principal(
        &self,
        identity: &EnvelopeIdentity,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, ArmError<Self::Store, Self::Gates>>> + Send;
}

impl<A, K, G, U, T> BridgeArms for RequestAdmission<A, K, G, U, T>
where
    A: KeyAuthenticator,
    K: AdmittedKeyStore,
    G: AdmissionGates,
    U: UserReads,
    T: TeamLimits,
{
    type Store = K;
    type Gates = G;

    async fn open_envelope(
        &self,
        ctx: &ArmContext<'_>,
        server: &MCPServer,
        requested_name: &str,
        authorization_value: &str,
    ) -> Result<AdmittedEnvelope, ArmError<K, G>> {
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

    async fn admit_delegate(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
    ) -> Result<ArmCredentials, ArmError<K, G>> {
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
        let _routable = routable_name_or_error::<K::KeyFault, G::Rejection>(&target.server)?;
        let mut admitted = self.reload_principal(&identity).await?;
        self.live
            .enforce_live_policy(&mut admitted, &ctx.admission)
            .await?;
        let injected = inject(&target.server, &ctx.server_headers, &upstream_authorization)?;
        Ok((admitted, injected))
    }

    async fn admit_dual_credential(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
        explicit: ExplicitCredential,
    ) -> Result<ArmCredentials, ArmError<K, G>> {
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
            let detail = PrincipalMismatchDetail {
                error: "oauth_principal_mismatch",
            };
            return Err(RequestAdmissionError::Http {
                status: 403,
                detail: serde_json::to_value(detail).unwrap_or(JsonValue::Null),
            });
        }
        Ok((
            explicit.auth,
            inject(&target.server, &ctx.server_headers, &upstream_authorization)?,
        ))
    }

    async fn admit_authorization(
        &self,
        ctx: &ArmContext<'_>,
        target: &BridgeSelection,
        authorization_value: &str,
    ) -> Result<ArmCredentials, ArmError<K, G>> {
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

    async fn reload_principal(
        &self,
        identity: &EnvelopeIdentity,
    ) -> Result<UserAPIKeyAuth, ArmError<K, G>> {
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
fn routable_name_or_error<K, G>(server: &MCPServer) -> Result<&str, RequestAdmissionError<K, G>>
where
    K: Error + 'static,
    G: Error + 'static,
{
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
        .ok_or_else(|| RequestAdmissionError::Http {
            status: 500,
            detail: JsonValue::String(NO_ROUTABLE_NAME.to_owned()),
        })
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
    let header = routable_name_or_error(server)?;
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
