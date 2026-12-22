use std::future::{Future, ready};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_server_guardrails::guardrails::unified_guardrail::hooks::CallResponse;

use super::*;

struct ProviderlessSelfRecord {
    records: usize,
    fails: bool,
}

struct ProviderlessRunConfig {
    records: usize,
    fails: bool,
    records_own_information: bool,
}

enum ProviderlessOutcome {
    Pass,
    Fail,
}

impl ProviderlessRunConfig {
    const fn wrapper_record() -> Self {
        Self {
            records: 0,
            fails: false,
            records_own_information: false,
        }
    }

    const fn self_records(records: usize, outcome: ProviderlessOutcome) -> Self {
        Self {
            records,
            fails: matches!(outcome, ProviderlessOutcome::Fail),
            records_own_information: true,
        }
    }
}

impl GuardrailContract for ProviderlessSelfRecord {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        append_providerless_records(request_data, self.records);
        let outcome = if self.fails {
            Err(GuardrailFailure::Http {
                status: 400,
                detail: "blocked".to_owned(),
            })
        } else {
            Ok(inputs)
        };
        ready(outcome)
    }
}

fn append_providerless_records(request_data: &mut BTreeMap<String, GuardrailValue>, count: usize) {
    let bucket_key = if request_data.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    };
    let bucket = request_data
        .entry(bucket_key.to_owned())
        .or_insert_with(|| GuardrailValue::Object(BTreeMap::new()));
    let GuardrailValue::Object(metadata) = bucket else {
        return;
    };
    let records = metadata
        .entry("standard_logging_guardrail_information".to_owned())
        .or_insert_with(|| GuardrailValue::Array(Vec::new()));
    let GuardrailValue::Array(entries) = records else {
        return;
    };
    for _ in 0..count {
        entries.push(guard_value(
            r#"{"guardrail_name":"filter","guardrail_status":"guardrail_intervened"}"#,
        ));
    }
}

fn config_with_extra(extra: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!("{CONFIG}{extra}"))
    .expect("the config parses")
}

fn base_config() -> Config {
    config_with_extra("")
}

fn bare_state_with(config: &Config) -> Arc<ServerState> {
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .expect("the chat executor builds");
    let shared = shared_from_process(config, &chat, Arc::new(PythonHooks::new(None)))
        .expect("the shared state builds");
    Arc::new(ServerState::new(config, Arc::new(chat), shared))
}

async fn loaded_state_with(config: &Config) -> Arc<ServerState> {
    let state = bare_state_with(config);
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .expect("the guardrails start");
    let registry = translation_registry(&state).expect("the translation registry builds");
    install_translations(&state.shared.proxy_logging, registry).expect("the registry installs");
    state
}

async fn loaded_state() -> Arc<ServerState> {
    loaded_state_with(&base_config()).await
}

async fn filter_callback(state: &ServerState) -> Arc<dyn ProxyCallback> {
    callbacks(&state.shared.proxy_logging)
        .await
        .into_iter()
        .find(|callback| {
            callback
                .guardrail()
                .and_then(|guardrail| guardrail.guardrail_name())
                == Some("filter")
        })
        .expect("the content filter callback is listed")
}

async fn providerless_run(
    state: &ServerState,
    config: ProviderlessRunConfig,
) -> (
    Arc<ProductionUnifiedHooks>,
    GuardrailToRun<ProviderlessSelfRecord>,
) {
    let production = unified_hooks(state).expect("the production hooks build");
    let callback = filter_callback(state).await;
    let live = callback
        .guardrail()
        .and_then(|guardrail| guardrail.as_live())
        .expect("the filter callback is live");
    let mut base = (*live.base).clone();
    base.settings.switches.records_own_information = config.records_own_information;
    let run = GuardrailToRun {
        guardrail: Arc::new(ProviderlessSelfRecord {
            records: config.records,
            fails: config.fails,
        }),
        base: Arc::new(base),
        skip_flags: PipelineGuardrail::skip_flags(live),
    };
    (production, run)
}

fn principal() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#)
        .expect("the principal parses")
}

fn standard_records(data: &BTreeMap<String, GuardrailValue>) -> &[GuardrailValue] {
    let bucket = data
        .get("litellm_metadata")
        .or_else(|| data.get("metadata"))
        .expect("the metadata bucket exists");
    let GuardrailValue::Object(fields) = bucket else {
        panic!("the metadata bucket is an object");
    };
    let Some(GuardrailValue::Array(records)) = fields.get("standard_logging_guardrail_information")
    else {
        panic!("standard logging records are an array");
    };
    records
}

#[derive(Clone, Copy)]
enum ProviderlessHook {
    PreCall,
    PostCall,
}

async fn run_providerless(
    production: &ProductionUnifiedHooks,
    run: &GuardrailToRun<ProviderlessSelfRecord>,
    request_data: &mut BTreeMap<String, GuardrailValue>,
    hook: ProviderlessHook,
) -> Result<(), GuardrailFailure> {
    let key_fields = BTreeMap::new();
    let caller = principal();
    let request = HookRequest {
        data: request_data,
        user_api_key_dict: &key_fields,
        principal: &caller,
        logging_obj: None,
        logging_call_type: None,
    };
    match hook {
        ProviderlessHook::PostCall => production
            .unified
            .post_call_success(
                Some(run),
                request,
                CallResponse {
                    body: guard_value(CLEAN_RESPONSE),
                    kind: ResponseKind::ChatCompletion,
                },
            )
            .await
            .map(|_response| ()),
        ProviderlessHook::PreCall => {
            production
                .unified
                .pre_call(InputCall {
                    guardrail: Some(run),
                    request,
                    call_type: HookCallType::Known(CallType::Acompletion),
                })
                .await
        }
    }
}

#[tokio::test]
async fn unified_hooks_keeps_wrapper_record_after_non_array_prior_value() {
    let state = loaded_state().await;
    let (production, run) = providerless_run(&state, ProviderlessRunConfig::wrapper_record()).await;
    let mut request_data = guard_map(CLEAN_REQUEST);
    request_data.insert(
        "metadata".to_owned(),
        guard_value(r#"{"standard_logging_guardrail_information":"prior"}"#),
    );
    run_providerless(
        &production,
        &run,
        &mut request_data,
        ProviderlessHook::PreCall,
    )
    .await
    .expect("the guardrail passes");
    let GuardrailValue::Object(metadata) = request_data
        .get("metadata")
        .expect("metadata remains selected")
    else {
        panic!("the metadata bucket is an object");
    };
    let Some(GuardrailValue::Array(records)) =
        metadata.get("standard_logging_guardrail_information")
    else {
        panic!("the records are an array");
    };
    assert_eq!(records.len(), 2_usize);
    assert_eq!(records[0], GuardrailValue::Text("prior".to_owned()));
    let GuardrailValue::Object(wrapper) = &records[1] else {
        panic!("the wrapper record is an object");
    };
    assert!(wrapper.contains_key("guardrail_provider"));
}

#[tokio::test]
async fn unified_hooks_keeps_one_providerless_guardrail_self_record() {
    let state = loaded_state().await;
    let config = ProviderlessRunConfig::self_records(1, ProviderlessOutcome::Fail);
    let (production, run) = providerless_run(&state, config).await;
    let mut request_data = guard_map(CLEAN_REQUEST);
    let outcome = run_providerless(
        &production,
        &run,
        &mut request_data,
        ProviderlessHook::PreCall,
    )
    .await;
    assert!(matches!(
        outcome,
        Err(GuardrailFailure::Http { status: 400, .. })
    ));
    let records = standard_records(&request_data);
    assert_eq!(records.len(), 1_usize);
    let GuardrailValue::Object(record) = records.first().expect("the self-record") else {
        panic!("the self-record is an object");
    };
    assert!(!record.contains_key("guardrail_provider"));
}

#[tokio::test]
async fn unified_hooks_keeps_every_providerless_record_when_guardrail_owns_records() {
    let state = loaded_state().await;
    let config = ProviderlessRunConfig::self_records(2, ProviderlessOutcome::Pass);
    let (production, run) = providerless_run(&state, config).await;
    let mut request_data = guard_map(CLEAN_REQUEST);
    run_providerless(
        &production,
        &run,
        &mut request_data,
        ProviderlessHook::PreCall,
    )
    .await
    .expect("the guardrail passes");
    let records = standard_records(&request_data);
    assert_eq!(records.len(), 2_usize);
}

#[tokio::test]
async fn unified_hooks_post_call_failure_keeps_one_providerless_self_record() {
    let state = loaded_state().await;
    let config = ProviderlessRunConfig::self_records(1, ProviderlessOutcome::Fail);
    let (production, run) = providerless_run(&state, config).await;
    let mut request_data = guard_map(CLEAN_REQUEST);
    run_providerless(
        &production,
        &run,
        &mut request_data,
        ProviderlessHook::PostCall,
    )
    .await
    .expect_err("the guardrail blocks");
    let records = standard_records(&request_data);
    assert_eq!(records.len(), 1_usize);
    let GuardrailValue::Object(record) = records.first().expect("the self-record") else {
        panic!("the self-record is an object");
    };
    assert!(!record.contains_key("guardrail_provider"));
}
