use betterlite_auth::auxiliary_routes::MCP_ROUTES;
use betterlite_auth::route_match::classifier::is_llm_api_route;
use betterlite_auth::route_match::templates::{RouteValue, check_route_access};
use betterlite_config::sections::request_headers::Settings as HeadersSettings;
use betterlite_models::decisions::Json;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use indexmap::IndexMap;

use crate::api::request_destination::RequestData;
use crate::api::request_headers::SpanContext;
use crate::api::request_headers::backend_call::{BackendCallArguments, backend_call_arguments};
use crate::api::request_headers::header_metadata::add_header_metadata;
use crate::api::request_headers::provider_headers::ProviderHeaders;
use crate::api::request_headers::trace_context::add_otel_trace_id;
use crate::api::request_headers::user_mapping::{internal_user_from_mapping, user_from_headers};
use crate::api::request_metadata_safety::metadata::MetadataField;
// ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
use crate::api::request_metadata_safety::metadata::metadata_variable_name_for_route;
// ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
use crate::api::request_metadata_safety::session::apply_missing_session_id_policy;
// ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
use crate::api::request_metadata_safety::snapshot::refresh_proxy_server_request_body_snapshot;
use crate::api::request_model_overrides::RequestModelOverridesService;
use crate::api::request_setup_options::SetupDiagnostic;
use crate::api::request_setup_options::session::missing_session_stage;

use super::controls::{strip_root_controls, strip_user_api_key_prefix};
use super::error::RequestIntakeError;
use super::handoff::{Handoff, HandoffOutcome, finish_handoff};
use super::identity::apply_identity;
use super::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput, RequestIntakeResult, SecretFields,
};
use super::metadata_flow::{
    add_provider_headers, apply_api_version, apply_backend_arguments, apply_cache_control,
    headers_object, initialize_slot, late_strips, merge_request_metadata, pop_and_normalize,
    write_slot,
};
use super::projection::{Projection, project_principal};
use super::settings::{IntakeClock, IntakeObserver, IntakeSettings, IntakeSetup};
use super::stages::{
    HeaderStage, PolicyFlags, apply_model_group_headers, apply_user_projection, effective_query,
    forward_provider_key, prepare_headers, proxy_server_request, span_context_from_json,
};

const PROXY_SERVER_REQUEST_KEY: &str = "proxy_server_request";
const SECRET_FIELDS_KEY: &str = "secret_fields";

pub struct RequestIntake<'service> {
    pub settings: &'service IntakeSettings,
    pub request_headers: &'service HeadersSettings,
    pub setup: &'service IntakeSetup,
    pub overrides: &'service RequestModelOverridesService,
    pub policies: &'service PolicyRegistry,
    pub attachments: &'service AttachmentRegistry,
    pub clock: &'service dyn IntakeClock,
    pub observer: &'service dyn IntakeObserver,
}

impl RequestIntake<'_> {
    pub fn run(
        &self,
        input: RequestIntakeInput,
    ) -> Result<RequestIntakeResult, RequestIntakeError> {
        let flags = PolicyFlags::new(&input.principal.facts);
        let headers = prepare_headers(&input.request, self.settings, flags.allow_opt_out.0);
        // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
        let slot = metadata_variable_name_for_route(&input.request.route);
        let mut run = IntakeRun::new(self, input, flags, headers, slot);
        let outcome = run.execute()?;
        let result = run.into_result(outcome);
        self.observer.record(&result);
        Ok(result)
    }
}

// one request's ordered steps, so each step takes only the fields it reads
struct IntakeRun<'service> {
    settings: &'service IntakeSettings,
    request_headers: &'service HeadersSettings,
    setup: &'service IntakeSetup,
    overrides: &'service RequestModelOverridesService,
    policies: &'service PolicyRegistry,
    attachments: &'service AttachmentRegistry,
    clock: &'service dyn IntakeClock,
    flags: PolicyFlags,
    headers: HeaderStage,
    slot: MetadataField,
    data: RequestData,
    request: RequestFacts,
    principal: IntakePrincipal,
    version: Option<String>,
    carried_budget: IndexMap<String, Json>,
    diagnostics: Vec<SetupDiagnostic>,
    backend: BackendCallArguments,
    provider: ProviderHeaders,
    secret_fields: SecretFields,
    user: Option<String>,
    internal_user_id: Option<String>,
}

impl<'service> IntakeRun<'service> {
    fn new(
        intake: &RequestIntake<'service>,
        input: RequestIntakeInput,
        flags: PolicyFlags,
        headers: HeaderStage,
        slot: MetadataField,
    ) -> Self {
        let RequestIntakeInput {
            data,
            request,
            principal,
            version,
            carried_budget,
        } = input;
        Self {
            settings: intake.settings,
            request_headers: intake.request_headers,
            setup: intake.setup,
            overrides: intake.overrides,
            policies: intake.policies,
            attachments: intake.attachments,
            clock: intake.clock,
            flags,
            headers,
            slot,
            data,
            request,
            principal,
            version,
            carried_budget,
            diagnostics: Vec::new(),
            backend: BackendCallArguments::default(),
            provider: ProviderHeaders::default(),
            secret_fields: SecretFields::default(),
            user: None,
            internal_user_id: None,
        }
    }

    fn execute(&mut self) -> Result<HandoffOutcome, RequestIntakeError> {
        self.prepare()?;
        self.transport()?;
        let start_time = self.project()?;
        finish_handoff(Handoff {
            data: &mut self.data,
            slot: self.slot,
            principal: &self.principal,
            setup: self.setup,
            overrides: self.overrides,
            policies: self.policies,
            attachments: self.attachments,
            limits: self.settings.limits,
            clock: self.clock,
            diagnostics: &mut self.diagnostics,
            start_time,
        })
    }

    fn prepare(&mut self) -> Result<(), RequestIntakeError> {
        strip_root_controls(&mut self.data, self.flags.allow_mock.0);
        pop_and_normalize(&mut self.data, self.settings.limits)?;
        strip_user_api_key_prefix(&mut self.data);
        if self.settings.forward_provider_auth.0 {
            forward_provider_key(&mut self.data, &self.headers.forwarded);
        }
        let arrival_time = self
            .request
            .received_at
            .unwrap_or_else(|| self.clock.now_seconds());
        let snapshot =
            proxy_server_request(&self.request, &self.headers.safe, &self.data, arrival_time);
        self.data
            .insert(PROXY_SERVER_REQUEST_KEY.to_owned(), snapshot);
        apply_api_version(&mut self.data, effective_query(&self.request));
        initialize_slot(&mut self.data, self.slot);
        let backend = backend_call_arguments(
            &self.headers.forwarded,
            &self.data,
            &self.principal.facts,
            self.request_headers,
        )?;
        apply_backend_arguments(&mut self.data, &backend);
        self.backend = backend;
        add_header_metadata(
            &self.headers.forwarded,
            &mut self.data,
            self.slot,
            self.settings.limits,
        );
        let parent_span = span_context(&self.principal, &self.request);
        add_otel_trace_id(&mut self.data, self.slot, parent_span);
        let inference = is_llm_api_route(&RouteValue::Text(self.request.route.as_str()))
            && !check_route_access(&self.request.route, MCP_ROUTES);
        let policy = self.setup.settings.missing_session_id.as_ref();
        // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
        apply_missing_session_id_policy(&mut self.data, self.slot, policy, inference);
        if let Some(diagnostic) = missing_session_stage(
            &mut self.data,
            self.slot,
            policy,
            inference,
            &self.setup.session_ids,
        )? {
            self.diagnostics.push(diagnostic);
        }
        write_slot(
            &mut self.data,
            self.slot,
            "headers",
            headers_object(&self.headers.safe),
        );
        Ok(())
    }

    fn transport(&mut self) -> Result<(), RequestIntakeError> {
        apply_model_group_headers(
            &mut self.data,
            &self.principal,
            &self.headers.forwarded,
            self.request_headers,
            self.settings,
        )?;
        let internal_user_id = internal_user_from_mapping(
            &self.headers.forwarded,
            &self.request_headers.user_header_mappings,
        );
        if let Some(user_id) = &internal_user_id {
            // LiteLLM sets user_api_key_dict.user_id before the principal projection reads it
            self.principal.facts.user_id = Some(user_id.clone());
        }
        let user = user_from_headers(&self.headers.forwarded, self.request_headers);
        apply_user_projection(
            &mut self.data,
            &mut self.principal,
            user.as_deref(),
            self.settings.overwrite_user_with_key_hash.0,
        );
        self.user = user;
        self.internal_user_id = internal_user_id;
        self.secret_fields = SecretFields {
            raw_headers: self.request.headers.clone(),
        };
        self.data
            .insert(SECRET_FIELDS_KEY.to_owned(), self.secret_fields.to_json());
        apply_api_version(&mut self.data, effective_query(&self.request));
        self.provider = add_provider_headers(&mut self.data, self.slot, &self.headers.forwarded);
        apply_cache_control(&mut self.data, &self.request.headers)?;
        late_strips(
            &mut self.data,
            self.flags.allow_opt_out,
            self.flags.allow_pricing,
            self.settings.turn_off_message_logging,
        );
        // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
        refresh_proxy_server_request_body_snapshot(&mut self.data, None, false);
        merge_request_metadata(&mut self.data, self.slot);
        Ok(())
    }

    fn project(&mut self) -> Result<f64, RequestIntakeError> {
        project_principal(Projection {
            data: &mut self.data,
            slot: self.slot,
            principal: &self.principal,
            settings: self.settings,
            carried_budget: &self.carried_budget,
            version: self.version.as_deref(),
            request: &self.request,
            safe_headers: &self.headers.safe,
        })?;
        let start_time = self.clock.now_seconds();
        apply_identity(&mut self.data, self.slot, &self.request, self.settings);
        Ok(start_time)
    }

    fn into_result(self, outcome: HandoffOutcome) -> RequestIntakeResult {
        RequestIntakeResult {
            data: self.data,
            metadata_variable_name: self.slot,
            backend: self.backend,
            provider: self.provider,
            user: self.user,
            internal_user_id: self.internal_user_id,
            diagnostics: self.diagnostics,
            excluded_policies: outcome.excluded_policies,
            event: outcome.event,
            secret_fields: self.secret_fields,
        }
    }
}

fn span_context(principal: &IntakePrincipal, request: &RequestFacts) -> Option<SpanContext> {
    match &principal.parent_otel_span {
        Some(value) => span_context_from_json(value),
        None => request.parent_span,
    }
}
