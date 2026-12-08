mod setup;
mod tests;

use std::collections::BTreeMap;

use betterlite_config::sections::request_headers::Settings as HeadersSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::error::RequestIntakeError;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput, RequestIntakeResult,
};
use betterlite_core::api::request_intake::pipeline::RequestIntake;
use betterlite_core::api::request_intake::settings::{
    IntakeClock, IntakeSettings, NoopObserver, PlaintextDecryption,
};
use betterlite_core::api::request_model_overrides::RequestModelOverridesService;
use betterlite_core::api::request_setup::error::RequestSetupError;
use betterlite_core::api::request_setup::finish::RequestSetup;
use betterlite_core::api::request_setup::input::{
    ClientAddress, RequestSetupInput, RequestSetupResult,
};
use betterlite_core::api::request_setup_options::{
    RandomSessionIds, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::{PolicyRegistry, RawPolicy};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

const FORWARDED_FOR_HEADER: &str = "x-forwarded-for";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    data: RequestData,
    request: RequestSpec,
    principal: IntakePrincipal,
    via_virtual_key: bool,
    version: Option<String>,
    general_settings: Option<IndexMap<String, Json>>,
    #[serde(default)]
    litellm_settings: IndexMap<String, Json>,
    #[serde(default)]
    carried_budget: IndexMap<String, Json>,
    #[serde(default)]
    credentials: Vec<CredentialSpec>,
    #[serde(default)]
    policies: BTreeMap<String, RawPolicy>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestSpec {
    method: String,
    url: String,
    route: String,
    #[serde(default)]
    query: Vec<(String, String)>,
    #[serde(default)]
    query_unavailable: bool,
    #[serde(default)]
    headers: Vec<(String, String)>,
    client_host: Option<String>,
    received_at: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialSpec {
    credential_name: String,
    credential_values: IndexMap<String, Json>,
}

struct FixedClock(f64);

impl IntakeClock for FixedClock {
    fn now_seconds(&self) -> f64 {
        self.0
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut calls = Vec::with_capacity(input.calls.len());
        for call in &input.calls {
            calls.push(run_call(call)?);
        }
        Ok(json!({ "calls": calls }))
    }
}

fn run_call(call: &Call) -> Result<Value, Box<HelperError>> {
    let principal = IntakePrincipal {
        via_virtual_key: call.via_virtual_key,
        ..call.principal.clone()
    };
    let result = run_intake(call, principal.clone()).map_err(|error| {
        let facts = error.facts();
        setup::boxed_error(
            "RequestIntakeError",
            (facts.status, facts.error_type, facts.param, facts.code),
            error.to_string(),
        )
    })?;
    let finished = run_tail(call, &principal, result).map_err(|error| {
        let facts = error.facts();
        setup::boxed_error(
            "RequestSetupError",
            (facts.status, facts.error_type, facts.param, facts.code),
            error.to_string(),
        )
    })?;
    Ok(serde_json::to_value(setup::normalized(finished.data))?)
}

fn run_intake(
    call: &Call,
    principal: IntakePrincipal,
) -> Result<RequestIntakeResult, RequestIntakeError> {
    let settings: IntakeSettings = setup::intake_settings(call);
    let pipeline = RequestIntake {
        settings: &settings,
        request_headers: &HeadersSettings::default(),
        setup: &RequestSetupOptions {
            settings: RequestSetupSettings {
                callback_disabling: true,
                missing_session_id: None,
                otel_v2_enabled: false,
                default_team_settings: Vec::new(),
                allowed_hosts: Vec::new(),
            },
            session_ids: RandomSessionIds,
            decryption: PlaintextDecryption,
            environment: BTreeMap::new(),
        },
        overrides: &RequestModelOverridesService::default(),
        policies: &PolicyRegistry::default(),
        attachments: &AttachmentRegistry::default(),
        clock: &FixedClock(call.request.received_at),
        observer: &NoopObserver,
    };
    pipeline.run(RequestIntakeInput {
        data: call.data.clone(),
        request: facts(&call.request),
        principal,
        version: call.version.clone(),
        carried_budget: call.carried_budget.clone(),
    })
}

fn run_tail(
    call: &Call,
    principal: &IntakePrincipal,
    result: RequestIntakeResult,
) -> Result<RequestSetupResult, RequestSetupError> {
    let overrides = setup::overrides(call);
    let policies = setup::policies(call)?;
    let setup_settings = setup::forwarded_for(call);
    let attachments = AttachmentRegistry::default();
    let metadata_variable_name = result.metadata_variable_name;
    RequestSetup {
        settings: &setup_settings,
        overrides: &overrides,
        policies: &policies,
        attachments: &attachments,
        limits: ApiLimits::default(),
    }
    .run(RequestSetupInput {
        data: result.data,
        source: call.data.clone(),
        principal: principal.clone(),
        metadata_variable_name,
        client: ClientAddress {
            forwarded_for: header(&call.request.headers, FORWARDED_FOR_HEADER),
            client_host: call.request.client_host.clone(),
        },
    })
}

fn facts(spec: &RequestSpec) -> RequestFacts {
    RequestFacts {
        method: spec.method.clone(),
        url: spec.url.clone(),
        route: spec.route.clone(),
        query: spec.query.clone(),
        query_unavailable: spec.query_unavailable,
        headers: spec.headers.iter().cloned().collect(),
        excluded_header_names: Vec::new(),
        client_host: spec.client_host.clone(),
        received_at: Some(spec.received_at),
        parent_span: None,
    }
}

fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(given, _value)| given.eq_ignore_ascii_case(name))
        .map(|(_given, value)| value.clone())
}
