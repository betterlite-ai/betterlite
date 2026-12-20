#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::sync::{Arc, PoisonError, Weak};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use futures_util::future::BoxFuture;
use rstest::rstest;

use super::a2a_text::A2aResponseText;
use super::deferral::PolicyDeferral;
use super::deployments::RouterGuardrails;
use super::live::LiveGuardrails;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, ProxyCallback,
};
use crate::guardrails::hook_execution::execute::GuardrailBases as _;
use crate::guardrails::pipeline_executor::hooks::{
    PipelineGuardrail, PipelineGuardrailLookup as _,
};
use crate::guardrails::pipeline_slots::deferral::DeferralContext as _;
use crate::guardrails::pipeline_slots::model_guardrails::DeploymentGuardrails as _;
use crate::guardrails::pipeline_slots::streaming::{PipelineCallbacks as _, StreamingSupport};
use crate::guardrails::post_call_hooks::chunk::A2aText as _;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::proxy_logging::state::{CallbackEntry, ProxyLogging, listed_callbacks};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::server::inputs::StartupOutputs;

const CONFIG: &str = "guardrails:\n  - guardrail_name: filter\n    litellm_params: {guardrail: litellm_content_filter, mode: pre_call, blocked_words: [{keyword: forbidden, action: BLOCK}]}\npolicies:\n  filtered: {guardrails: {add: [filter]}}\nmodel_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key}}\n";
const GUARDED: &str = r#"{"model_name":"g","litellm_params":{"model":"openai/up","guardrails":["filter"]},"model_info":{"id":"dep-1"}}"#;
const PLAIN: &str =
    r#"{"model_name":"g","litellm_params":{"model":"openai/up"},"model_info":{"id":"dep-2"}}"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Logger,
    Guardrail,
}

// a listed callback whose every fact a case sets; switched answers scan_raw_request and covers_full_request, and as_live keeps its default
struct FakeCallback {
    name: &'static str,
    role: Role,
    overrides: HookOverrides,
    native: bool,
    base: Option<Arc<GuardrailBase>>,
    switched: bool,
    skip: GuardrailSkipFlags,
}

impl FakeCallback {
    fn named(name: &'static str, base: Option<Arc<GuardrailBase>>) -> Self {
        Self {
            name,
            role: Role::Guardrail,
            overrides: HookOverrides::default(),
            native: false,
            base,
            switched: false,
            skip: GuardrailSkipFlags::default(),
        }
    }

    fn logger() -> Self {
        let mut logger = Self::named("logger", None);
        logger.role = Role::Logger;
        logger
    }
}

impl ProxyCallback for FakeCallback {
    fn overrides(&self) -> HookOverrides {
        self.overrides
    }
    fn class_name(&self) -> &'static str {
        "FakeCallback"
    }
    fn is_base_logger(&self) -> bool {
        false
    }
    fn enforces_request_content(&self) -> bool {
        false
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        self.native
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        let guardrail: &dyn GuardrailCallback = self;
        (self.role == Role::Guardrail).then_some(guardrail)
    }
    fn apply_guardrail<'call>(
        &'call self,
        mut inputs: GuardrailApiInputs,
        _data: &'call mut Object,
        _input_type: GuardrailInputType,
    ) -> BoxFuture<'call, Result<GuardrailApiInputs, GuardrailFailure>> {
        inputs.texts = Some(vec![self.name.to_owned()]);
        Box::pin(ready(Ok(inputs)))
    }
}

impl GuardrailCallback for FakeCallback {
    fn guardrail_name(&self) -> Option<&str> {
        Some(self.name)
    }
    fn run_in_parallel(&self) -> bool {
        false
    }
    fn scan_raw_request(&self) -> bool {
        self.switched
    }
    fn use_native_during_call_hook(&self) -> bool {
        false
    }
    fn event_hook_is_set(&self) -> bool {
        true
    }
    fn moderation_check(&self) -> Option<&str> {
        None
    }
    fn should_run_guardrail(
        &self,
        _data: &JsonMap,
        _event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        Ok(true)
    }
    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
    fn skip_flags(&self) -> GuardrailSkipFlags {
        self.skip
    }
    fn base(&self) -> Option<Arc<GuardrailBase>> {
        self.base.as_ref().map(Arc::clone)
    }
    fn covers_full_request(&self) -> bool {
        self.switched
    }
}

async fn load_config(outputs: &StartupOutputs) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .unwrap();
    start_from_config(
        &outputs.guardrail_runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    outputs
        .policies
        .init_policies(&config.sections.policy_engine)
        .await
        .unwrap();
}

async fn loaded() -> StartupOutputs {
    let outputs = StartupOutputs::in_memory().unwrap();
    load_config(&outputs).await;
    outputs
}

fn live(logging: &Arc<ProxyLogging>) -> LiveGuardrails {
    LiveGuardrails {
        logging: Arc::downgrade(logging),
    }
}

fn register(logging: &ProxyLogging, callback: FakeCallback) {
    logging
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(CallbackEntry::Built(Arc::new(callback)));
}

// the content filter's own base, so a fake can carry a real one
async fn filter_base(logging: &Arc<ProxyLogging>) -> Arc<GuardrailBase> {
    callbacks(logging).await;
    let found = live(logging).find("filter").unwrap();
    Arc::clone(found.guardrail_base())
}

fn data(wire: &str) -> JsonMap {
    serde_json::from_str(wire).unwrap()
}

fn a2a(wire: &str) -> JsonObject {
    serde_json::from_str(wire).unwrap()
}

#[tokio::test]
async fn hook_ports_lookup_answers_the_listed_guardrail_by_name() {
    let outputs = loaded().await;
    let guardrails = live(&outputs.proxy_logging);
    assert!(guardrails.find("filter").is_none());
    assert!(guardrails.find_guardrail_callback("filter").is_none());
    let listed = callbacks(&outputs.proxy_logging).await;
    assert_eq!(listed_callbacks(&outputs.proxy_logging).len(), listed.len());
    let found = guardrails.find("filter").unwrap();
    assert_eq!(found.guardrail_name(), Some("filter"));
    assert_eq!(
        found.guardrail_base().settings.guardrail_name.as_deref(),
        Some("filter")
    );
    let held: &dyn PipelineGuardrail = found.live_callback().unwrap();
    assert!(Arc::ptr_eq(found.guardrail_base(), held.guardrail_base()));
    assert_eq!(found.hook_surface(), held.hook_surface());
    assert_eq!(
        found.records_own_information(),
        held.records_own_information()
    );
    assert_eq!(
        found.messages_cover_full_request(),
        held.messages_cover_full_request()
    );
    assert_eq!(found.scan_raw_request(), held.scan_raw_request());
    assert_eq!(found.skip_flags(), held.skip_flags());
    assert!(guardrails.find("unknown").is_none());
    assert!(guardrails.find_guardrail_callback("unknown").is_none());
}

#[tokio::test]
async fn hook_ports_bases_answer_the_callback_s_own_base() {
    let outputs = loaded().await;
    let guardrails = live(&outputs.proxy_logging);
    register(&outputs.proxy_logging, FakeCallback::logger());
    register(
        &outputs.proxy_logging,
        FakeCallback::named("baseless", None),
    );
    let listed = callbacks(&outputs.proxy_logging).await;
    let filter = guardrails.find("filter").unwrap();
    let filter_callback = listed
        .iter()
        .find(|callback| callback.class_name() == "ContentFilterGuardrail")
        .unwrap();
    let base = guardrails.base(filter_callback.as_ref()).unwrap();
    assert!(Arc::ptr_eq(&base, filter.guardrail_base()));
    let logger = listed.first().unwrap();
    assert!(logger.guardrail().is_none());
    assert!(guardrails.base(logger.as_ref()).is_none());
    let baseless = listed.get(1).unwrap();
    assert!(guardrails.base(baseless.as_ref()).is_none());
    assert!(guardrails.find("baseless").is_none());
    assert!(guardrails.find("logger").is_none());
}

#[tokio::test]
async fn hook_ports_lookup_takes_the_first_listed_name() {
    let outputs = loaded().await;
    let base = filter_base(&outputs.proxy_logging).await;
    register(&outputs.proxy_logging, FakeCallback::named("twin", None));
    register(
        &outputs.proxy_logging,
        FakeCallback::named("twin", Some(base)),
    );
    callbacks(&outputs.proxy_logging).await;
    let guardrails = live(&outputs.proxy_logging);
    assert!(guardrails.find("twin").is_none());
    assert!(guardrails.find_guardrail_callback("twin").is_some());
}

#[rstest]
#[case::plain(false)]
#[case::switched(true)]
#[tokio::test]
async fn hook_ports_listed_guardrail_reads_its_callback_s_facts(#[case] switched: bool) {
    let outputs = loaded().await;
    let filter = filter_base(&outputs.proxy_logging).await;
    let mut base = GuardrailBase::clone(&filter);
    base.settings.switches.records_own_information = switched;
    let skip = GuardrailSkipFlags {
        skip_system_message: Some(true),
        skip_tool_message: Some(false),
        scan_only_tool_results: None,
    };
    let mut fake = FakeCallback::named("fake", Some(Arc::new(base)));
    fake.switched = switched;
    fake.skip = skip;
    register(&outputs.proxy_logging, fake);
    callbacks(&outputs.proxy_logging).await;
    let found = live(&outputs.proxy_logging).find("fake").unwrap();
    assert_eq!(found.guardrail_name(), Some("fake"));
    assert_eq!(found.scan_raw_request(), switched);
    assert_eq!(found.records_own_information(), switched);
    assert_eq!(found.messages_cover_full_request(), switched);
    assert_eq!(found.skip_flags(), skip);
    assert!(found.live_callback().is_none());
}

#[tokio::test]
async fn hook_ports_listed_guardrail_runs_its_callback_s_hooks() {
    let outputs = loaded().await;
    let filter = filter_base(&outputs.proxy_logging).await;
    let mut fake = FakeCallback::named("fake", Some(filter));
    fake.overrides.apply_guardrail = true;
    fake.overrides.streaming.iterator = true;
    register(&outputs.proxy_logging, fake);
    callbacks(&outputs.proxy_logging).await;
    let found = live(&outputs.proxy_logging).find("fake").unwrap();
    assert_eq!(
        found.hook_surface(),
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: true,
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: false,
                own_streaming_iterator_hook: true,
            },
        }
    );
    let mut request: Object = BTreeMap::new();
    let applied = found
        .apply_guardrail(
            GuardrailApiInputs::default(),
            &mut request,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(applied.texts, Some(vec!["fake".to_owned()]));
}

#[rstest]
#[case::blocked("this is forbidden", true)]
#[case::clean("this is fine", false)]
#[tokio::test]
async fn hook_ports_listed_guardrail_applies_the_content_filter(
    #[case] said: &str,
    #[case] blocked: bool,
) {
    let outputs = loaded().await;
    callbacks(&outputs.proxy_logging).await;
    let found = live(&outputs.proxy_logging).find("filter").unwrap();
    let mut request: Object =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"earlier"}]}"#).unwrap();
    let inputs: GuardrailApiInputs =
        serde_json::from_str(&format!(r#"{{"texts":["{said}"]}}"#)).unwrap();
    let mut target = GuardrailLogTarget {
        litellm_params: Some(BTreeMap::new()),
        model_call_params: None,
    };
    let outcome = found
        .apply_guardrail(
            inputs,
            &mut request,
            GuardrailInputType::Request,
            Some(&mut target),
        )
        .await;
    if blocked {
        outcome.unwrap_err();
    } else {
        assert_eq!(outcome.unwrap().texts, Some(vec![said.to_owned()]));
    }
    let recorded = request.get("metadata").unwrap().clone();
    assert_eq!(
        target,
        GuardrailLogTarget {
            litellm_params: Some(BTreeMap::from([("metadata".to_owned(), recorded)])),
            model_call_params: None,
        }
    );
}

// hooks are apply_guardrail, use_native_lifecycle_hooks, the success hook and the iterator hook; support is unified, then streaming
#[rstest]
#[case::unified([true, false, false, false], [true, true])]
#[case::native_lifecycle([true, true, false, false], [false, false])]
#[case::native_with_success_hook([true, true, true, false], [false, true])]
#[case::success_hook_only([false, false, true, false], [false, true])]
#[case::success_and_iterator([false, false, true, true], [false, false])]
#[case::no_hooks([false, false, false, false], [false, false])]
#[tokio::test]
async fn hook_ports_pipeline_callbacks_answer_streaming_support(
    #[case] hooks: [bool; 4],
    #[case] support: [bool; 2],
) {
    let [apply, native, success, iterator] = hooks;
    let [unified_execution, streaming_execution] = support;
    let outputs = StartupOutputs::in_memory().unwrap();
    let mut fake = FakeCallback::named("fake", None);
    fake.overrides.apply_guardrail = apply;
    fake.native = native;
    fake.overrides.post_call.success = success;
    fake.overrides.streaming.iterator = iterator;
    register(&outputs.proxy_logging, fake);
    callbacks(&outputs.proxy_logging).await;
    assert_eq!(
        live(&outputs.proxy_logging).find_guardrail_callback("fake"),
        Some(StreamingSupport {
            unified_execution,
            streaming_execution,
        })
    );
}

#[tokio::test]
async fn hook_ports_pipeline_callbacks_answer_the_content_filter() {
    let outputs = loaded().await;
    callbacks(&outputs.proxy_logging).await;
    assert_eq!(
        live(&outputs.proxy_logging).find_guardrail_callback("filter"),
        Some(StreamingSupport {
            unified_execution: true,
            streaming_execution: true,
        })
    );
}

#[tokio::test]
async fn hook_ports_answer_nothing_once_the_logging_is_gone() {
    let outputs = loaded().await;
    callbacks(&outputs.proxy_logging).await;
    let gone = LiveGuardrails {
        logging: Weak::new(),
    };
    assert!(gone.find("filter").is_none());
    assert!(gone.find_guardrail_callback("filter").is_none());
    let deferral = PolicyDeferral {
        policies: Arc::clone(&outputs.policy_registry),
        logging: Weak::new(),
    };
    let requested = data(r#"{"model":"g","metadata":{"guardrails":["filter"]}}"#);
    assert!(
        deferral
            .standalone_pre_call_guardrails(&requested)
            .is_empty()
    );
}

#[rstest]
#[case::requested(r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"metadata":{"guardrails":["filter"]}}"#, &["filter"])]
#[case::not_requested(r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#, &[])]
#[case::requested_not_a_list(r#"{"model":"g","guardrails":"filter"}"#, &[])]
#[tokio::test]
async fn hook_ports_standalone_pre_call_names_the_guardrails_that_run(
    #[case] wire: &str,
    #[case] expected: &[&str],
) {
    let outputs = loaded().await;
    register(&outputs.proxy_logging, FakeCallback::logger());
    callbacks(&outputs.proxy_logging).await;
    let deferral = PolicyDeferral {
        policies: Arc::clone(&outputs.policy_registry),
        logging: Arc::downgrade(&outputs.proxy_logging),
    };
    let named: BTreeSet<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(deferral.standalone_pre_call_guardrails(&data(wire)), named);
}

#[tokio::test]
async fn hook_ports_deferral_resolves_policies_over_the_live_registry() {
    let outputs = StartupOutputs::in_memory().unwrap();
    let deferral = PolicyDeferral {
        policies: Arc::clone(&outputs.policy_registry),
        logging: Arc::downgrade(&outputs.proxy_logging),
    };
    assert!(deferral.resolved_policy_guardrails("filtered").is_empty());
    load_config(&outputs).await;
    assert_eq!(
        deferral.resolved_policy_guardrails("filtered"),
        vec!["filter".to_owned()]
    );
    assert!(deferral.resolved_policy_guardrails("unknown").is_empty());
}

#[tokio::test]
async fn hook_ports_deployments_read_the_router_installed_later() {
    let handle = Arc::new(RouterHandle::default());
    let deployments = RouterGuardrails {
        router: Arc::clone(&handle),
    };
    assert!(deployments.get_deployment("dep-1").is_none());
    assert!(deployments.get_model_list("g", None).is_empty());
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .unwrap();
    let mut parts = RouterParts::from_config(&config, false);
    parts.entries = [GUARDED, PLAIN]
        .iter()
        .map(|entry| serde_json::from_str::<ModelEntry>(entry).unwrap())
        .collect();
    assert!(handle.install(ProxyRouter::build(parts).unwrap()));
    let guarded = deployments.get_deployment("dep-1").unwrap();
    let filter = JsonValue::Array(vec![JsonValue::String("filter".to_owned())]);
    assert_eq!(guarded.guardrails, Some(filter.clone()));
    assert!(
        deployments
            .get_deployment("dep-2")
            .unwrap()
            .guardrails
            .is_none()
    );
    assert!(deployments.get_deployment("missing").is_none());
    let listed: Vec<Option<JsonValue>> = deployments
        .get_model_list("g", None)
        .into_iter()
        .map(|deployment| deployment.guardrails)
        .collect();
    assert_eq!(listed, vec![Some(filter), None]);
    assert!(deployments.get_model_list("other", None).is_empty());
}

#[tokio::test]
async fn hook_ports_deployments_list_the_config_s_deployment() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .unwrap();
    let handle = Arc::new(RouterHandle::default());
    assert!(handle.install_from_config(&config, false).unwrap());
    let deployments = RouterGuardrails { router: handle };
    let listed = deployments.get_model_list("g", None);
    assert_eq!(listed.len(), 1);
    assert!(listed.first().unwrap().guardrails.is_none());
}

#[test]
fn hook_ports_a2a_text_answers_the_message_result_s_text() {
    let response = a2a(
        r#"{"jsonrpc":"2.0","id":"1","result":{"kind":"message","role":"agent","parts":[{"kind":"text","text":"hello"},{"kind":"text","text":"world"}]}}"#,
    );
    assert_eq!(
        A2aResponseText.extract_text(&response).unwrap(),
        "hello world"
    );
}

#[rstest]
#[case::inside_the_depth(9, "deep")]
#[case::at_the_depth(10, "")]
fn hook_ports_a2a_text_reads_parts_ten_levels_deep(#[case] wrappers: usize, #[case] text: &str) {
    let part = (0..wrappers).fold(
        String::from(r#"{"kind":"text","text":"deep"}"#),
        |inner, _level| format!(r#"{{"parts":[{inner}]}}"#),
    );
    let response = a2a(&format!(
        r#"{{"jsonrpc":"2.0","id":"1","result":{{"parts":[{part}]}}}}"#
    ));
    assert_eq!(A2aResponseText.extract_text(&response).unwrap(), text);
}

#[test]
fn hook_ports_a2a_text_fails_on_a_body_that_is_not_a_message() {
    let response = a2a(r#"{"jsonrpc":"2.0","id":"1","result":{"message":"hello"}}"#);
    let error = A2aResponseText.extract_text(&response).unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 500,
            detail: "A2A message must be an object".to_owned(),
        }
    );
}
