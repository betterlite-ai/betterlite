use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::vigil_runtime::{API_KEY_VARIABLE, Settings, URL_VARIABLE};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_initializers::presidio::PresidioArgs;
use betterlite_guardrails::presidio_runtime::{
    PresidioDefaults, PresidioGuard, PresidioGuardParams,
};
use betterlite_guardrails::third_party_init_b::typesafe::TypeSafeArgs;
use betterlite_guardrails::third_party_init_b::vigil_guard::VigilGuardArgs;
use betterlite_guardrails::typesafe_runtime::{TypeSafeDefaults, TypeSafeGuard};
use betterlite_guardrails::vigil_guard::analysis::AnalyzePayload;
use betterlite_guardrails::vigil_guard::handler_protocol::{
    AsyncPostHandler, HttpResponse, RequestTimeout,
};
use betterlite_guardrails::vigil_guard::transient::TransportError;
use betterlite_guardrails::vigil_runtime::{VigilGuard, VigilGuardParams};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError as HttpTransportError;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use futures_util::future::BoxFuture;
use http::{HeaderMap, Method, StatusCode};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use super::error::DispatchError;
use super::live::{Build, ClassPorts, LiveGuardrail};
use betterlite_guardrails::hook_registry::{kind::HookKind, wire};
use betterlite_guardrails::third_party_hooks_a::conduct;
use betterlite_guardrails::xecguard_runtime::XecGuardGuard;
struct VigilPost {
    base: ProxiedClient,
    clients: Mutex<BTreeMap<Duration, ProxiedClient>>,
}
impl VigilPost {
    const fn new(base: ProxiedClient) -> Self {
        Self {
            base,
            clients: Mutex::new(BTreeMap::new()),
        }
    }
    fn client(&self, connect: Duration) -> Result<ProxiedClient, TransportError> {
        if connect == self.base.limits.connect_timeout {
            return Ok(self.base.clone());
        }
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = clients.get(&connect) {
            return Ok(cached.clone());
        }
        let limits = TransportLimits {
            connect_timeout: connect,
            ..self.base.limits
        };
        let mut built =
            ProxiedClient::build(base_builder().http1_only(), &self.base.policy, limits)
                .map_err(|_error| TransportError::Other)?;
        built.network_mock = self.base.network_mock;
        clients.insert(connect, built.clone());
        Ok(built)
    }
}
const fn map_transport(error: &HttpTransportError) -> TransportError {
    match error {
        HttpTransportError::Connect(_) => TransportError::Connect,
        HttpTransportError::ConnectTimeout(_) => TransportError::ConnectTimeout,
        HttpTransportError::Deadline(_) => TransportError::Timeout,
        HttpTransportError::Body(_)
        | HttpTransportError::BodyTooLarge { .. }
        | HttpTransportError::HeadersTooLarge { .. } => TransportError::RemoteProtocol,
        HttpTransportError::Rejected(_)
        | HttpTransportError::Build(_)
        | HttpTransportError::Request(_)
        | HttpTransportError::InvalidHeader { .. }
        | HttpTransportError::MultipartContentType { .. }
        | HttpTransportError::MultipartBoundaryHeader { .. }
        | HttpTransportError::MultipartBoundary { .. }
        | HttpTransportError::Mock(_)
        | HttpTransportError::Closed
        | HttpTransportError::DrainTimeout { .. }
        | HttpTransportError::TooManyRedirects { .. }
        | HttpTransportError::RedirectTarget { .. }
        | HttpTransportError::RedirectUrl { .. }
        | HttpTransportError::RedirectUserinfo
        | HttpTransportError::RedirectScheme { .. }
        | HttpTransportError::InsecureRedirect
        | HttpTransportError::RedirectBody => TransportError::Other,
    }
}
impl AsyncPostHandler for VigilPost {
    fn post<'call>(
        &'call self,
        url: &str,
        headers: &HeaderMap,
        json: &AnalyzePayload,
        timeout: RequestTimeout,
    ) -> BoxFuture<'call, Result<HttpResponse, TransportError>> {
        let request = match (Url::parse(url), serde_json::to_vec(json)) {
            (Ok(parsed_url), Ok(body)) => Ok(OutboundRequest {
                method: Method::POST,
                url: parsed_url,
                query: Vec::new(),
                headers: headers.clone(),
                body: RequestBody::Json(body),
                deadline: timeout.total,
            }),
            (Err(_), _) | (_, Err(_)) => Err(TransportError::Other),
        };
        let client = self.client(timeout.connect);
        Box::pin(async move {
            let outbound = request?;
            let answer = client?
                .send_buffered(outbound)
                .await
                .map_err(|error| map_transport(&error))?;
            let status = StatusCode::from_u16(answer.status)
                .map_err(|_error| TransportError::RemoteProtocol)?;
            Ok(HttpResponse {
                status,
                body: answer.body,
            })
        })
    }
}
// Fail at startup for a registered spec without a runtime, before accepting requests.
macro_rules! vendor_dispatch {
    ($($variant:ident => $wire:ident),+ $(,)?) => {
        pub(super) fn vendor<'ports>(
            &'ports self, kind: &HookKind, base: &GuardrailBase
        ) -> Result<Build<'ports>, DispatchError> {
            let pending: Build<'ports> = match kind {
                HookKind::SemanticGuard(args) => {
                    Box::pin(LiveGuardrail::semantic((**args).clone(), self))
                }
                HookKind::VigilGuard(args) => {
                    let vigil = (**args).clone();
                    Box::pin(async move { self.vigil(vigil) })
                }
                HookKind::Typesafe(args) => {
                    let typesafe = (**args).clone();
                    let settings = base.clone();
                    Box::pin(async move { self.typesafe(&typesafe, settings) })
                }
                HookKind::Xecguard(args) => {
                    let xec = (**args).clone();
                    let settings = base.clone();
                    Box::pin(async move {
                        let guard = XecGuardGuard::new(
                            &xec,
                            &self.xecguard,
                            settings,
                            self.client.client.clone(),
                        )?;
                        Ok(LiveGuardrail::Xecguard(Box::new(guard)))
                    })
                }
                HookKind::Conduct(args) => {
                    conduct::build(&**args)?;
                    return Err(DispatchError::NotBuilt { kind: wire::CONDUCT });
                }
                HookKind::Headroom(_) | HookKind::Compresr(_) => {
                    Box::pin(async { Ok(LiveGuardrail::Compression) })
                }
                $(HookKind::$variant(_) => return Err(DispatchError::NotBuilt { kind: wire::$wire }),)+
            };
            Ok(pending)
        }
    };
}
impl ClassPorts {
    vendor_dispatch! {
        Aim => AIM,
        Akto => AKTO,
        Aporia => APORIA,
        CiscoAiDefense => CISCO_AI_DEFENSE,
        CrowdstrikeAidr => CROWDSTRIKE_AIDR,
        Deepkeep => DEEP_KEEP,
        GenericGuardrailApi => GENERIC_GUARDRAIL_API,
        Grayswan => GRAYSWAN,
        GuardrailsAi => GUARDRAILS_AI,
        Lasso => LASSO,
        PanwPrismaAirs => PANW_PRISMA_AIRS,
        Pillar => PILLAR,
        Rubrik => RUBRIK,
        Straiker => STRAIKER,
        Agent365 => AGENT_365,
        AzurePromptShield => AZURE_PROMPT_SHIELD,
        AzureTextModerations => AZURE_TEXT_MODERATIONS,
        IbmGuardrails => IBM_GUARDRAILS,
        MicrosoftPurview => MICROSOFT_PURVIEW,
        ModelArmor => MODEL_ARMOR,
        OpenaiModeration => OPENAI_MODERATION,
        LitellmContentFilter => LITELLM_CONTENT_FILTER,
        McpJwtSigner => MCP_JWT_SIGNER,
        Promptguard => PROMPTGUARD,
        QostodianNexus => QOSTODIAN_NEXUS,
        Qualifire => QUALIFIRE,
        Singulr => SINGULR,
        ZscalerAiGuard => ZSCALER_AI_GUARD,
        BlockCodeExecution => BLOCK_CODE_EXECUTION,
        CustomCode => CUSTOM_CODE,
        Hiddenlayer => HIDDENLAYER,
        Javelin => JAVELIN,
        LlmAsAJudge => LLM_AS_A_JUDGE,
        Noma => NOMA,
        NomaV2 => NOMA_V2,
        Onyx => ONYX,
        Ovalix => OVALIX,
        Pangea => PANGEA,
        Repelloai => REPELLOAI,
        Alice => ALICE,
        CatoNetworks => CATO_NETWORKS,
        Dynamoai => DYNAMOAI,
        Enkryptai => ENKRYPTAI,
    }
    fn fallback_secret(&self, present: bool, key: &str) -> Option<SecretString> {
        if present {
            return None;
        }
        self.secrets.get_secret_str(key)
    }
    fn fallback_text(&self, present: bool, key: &str) -> Option<String> {
        self.fallback_secret(present, key)
            .map(|value| value.expose_secret().to_owned())
    }
    fn vigil(&self, args: VigilGuardArgs) -> Result<LiveGuardrail, DispatchError> {
        let defaults = Settings {
            api_base: self.fallback_text(args.api_base.is_some(), URL_VARIABLE),
            api_key: self.fallback_secret(args.api_key.is_some(), API_KEY_VARIABLE),
        };
        let guard = VigilGuard::new(VigilGuardParams {
            args,
            defaults,
            supported_event_hooks: None,
            strict_modes: false,
            handler: Arc::new(VigilPost::new(self.client.clone())),
        })?;
        Ok(LiveGuardrail::VigilGuard(Box::new(guard)))
    }
    pub(super) fn typesafe(
        &self,
        args: &TypeSafeArgs,
        base: GuardrailBase,
    ) -> Result<LiveGuardrail, DispatchError> {
        Ok(LiveGuardrail::Typesafe(Box::new(TypeSafeGuard::new(
            args,
            TypeSafeDefaults {
                api_base: self.fallback_text(args.api_base.is_some(), "TYPESAFE_API_BASE"),
                api_key: self.fallback_secret(args.api_key.is_some(), "TYPESAFE_API_KEY"),
            },
            base,
            self.client.client.clone(),
        )?)))
    }
    pub(super) async fn presidio(
        &self,
        args: PresidioArgs,
        base: GuardrailBase,
    ) -> Result<LiveGuardrail, DispatchError> {
        let defaults = PresidioDefaults {
            analyzer_api_base: self.fallback_text(
                args.presidio_analyzer_api_base.is_some(),
                "PRESIDIO_ANALYZER_API_BASE",
            ),
            anonymizer_api_base: self.fallback_text(
                args.presidio_anonymizer_api_base.is_some(),
                "PRESIDIO_ANONYMIZER_API_BASE",
            ),
        };
        let settings = self.presidio;
        let client = self.client.client.clone();
        let guard = self
            .client
            .tracker
            .spawn_blocking(move || {
                let params = PresidioGuardParams {
                    defaults,
                    settings: &settings,
                    logging_only: false,
                    callback_role: Some(args.role),
                };
                PresidioGuard::new(&args, &params, base, client)
            })
            .await??;
        Ok(LiveGuardrail::Presidio(Box::new(guard)))
    }
}
