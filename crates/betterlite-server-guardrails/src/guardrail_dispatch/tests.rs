#![cfg(test)]

mod callbacks;
mod hooks;

use super::classes::GuardrailClasses;
use super::live::{ClassPorts, LiveGuardrail};
use super::stream::{PresidioStream, StreamCall};
use crate::guardrail_ports::tool_policy::{AuthToolNames, StoreToolPolicies};
use crate::guardrails::callback_caps::traits::{GuardrailEvent, HookOverrides};
use crate::guardrails::pipeline_executor::hooks::{
    OwnGuardrailHooks as _, OwnPostCall, OwnPreCall, PipelineGuardrailLookup as _,
};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use betterlite_config::sections::{local_ttl_cache, presidio_runtime, xecguard_runtime};
use betterlite_config::types::ProxyTrust;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::ToolInputPolicy;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::callback::{
    CallbackScoping, CallbackSpec, GuardrailCallback,
};
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::integrations::CompressionKind;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, GuardrailUpdate, NewGuardrailRow, RowsError,
};
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_guardrails::hook_registry::ports::HookPorts;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_guardrails::presidio_response::wire::ChatModelResponse;
use betterlite_guardrails::presidio_streams::{StreamEvent, assembly::StreamAssembly};
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use tokio::sync::mpsc;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::routes::CallType;
use betterlite_db::budget_permission_rows::JsonData;
use std::future::{Future, pending, ready};
use std::sync::{Arc, Mutex};

use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::builder::SemanticRouterBuilder as _;
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::route::Route;
use betterlite_guardrails::semantic_guard_hook::scoring::{RouteChoice, SemanticRouteScorer as _};
use betterlite_semantic::{EmbedError, Vector};
use futures_util::future::BoxFuture;

use super::semantic::{EmbedderSlot, GuardEmbedder, RouterSemanticBuilder, SemanticError};

#[derive(Default)]
struct Embeddings {
    batches: Mutex<Vec<Vec<String>>>,
}

impl GuardEmbedder for Embeddings {
    fn embed<'call>(
        &'call self,
        model: &'call str,
        texts: &'call [String],
    ) -> BoxFuture<'call, Result<Vec<Vector>, EmbedError>> {
        Box::pin(async move {
            assert_eq!(model, "guard-model");
            self.batches.lock().unwrap().push(texts.to_vec());
            let mut vectors = Vec::new();
            for text in texts {
                vectors.push(match text.as_str() {
                    "orthogonal" => vec![0.0_f64, 1.0_f64],
                    "missing" => return Ok(Vec::new()),
                    "bad" => vec![0.0_f64, 0.0_f64],
                    "error" => return Err(EmbedError::Other("private details".to_owned())),
                    "stall" => return pending().await,
                    _ => vec![1.0_f64, 0.0_f64],
                });
            }
            Ok(vectors)
        })
    }
}

fn route(texts: &[&str], threshold: f64) -> Route {
    Route {
        name: "blocked".to_owned(),
        description: String::new(),
        utterances: texts.iter().map(|text| (*text).to_owned()).collect(),
        score_threshold: threshold,
    }
}

#[tokio::test]
async fn semantic_late_embedder() {
    let slot = EmbedderSlot::new();
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    let routes = vec![route(&["example"], 0.75)];
    let Err(error) = builder.build(routes.clone(), 0.75).await else {
        panic!("missing router was accepted");
    };
    assert_eq!(
        error.to_string(),
        "SemanticGuard requires llm_router for embeddings. Configure a model_list with an embedding model."
    );
    let embedder = Arc::new(Embeddings::default());
    slot.set(Arc::<Embeddings>::clone(&embedder))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    assert!(slot.set(Arc::new(Embeddings::default())).is_err());
    let scorer = builder.build(routes, 0.75).await.unwrap();
    assert!(scorer.score("orthogonal").await.unwrap().is_empty());
    assert_eq!(
        scorer.score("hit").await.unwrap(),
        [RouteChoice {
            name: Some("blocked".to_owned()),
            similarity_score: Some(1.0_f64),
        }]
    );
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [
            vec!["test"],
            vec!["example"],
            vec!["orthogonal"],
            vec!["hit"]
        ]
    );
}

#[tokio::test]
async fn semantic_route_mean() {
    let slot = EmbedderSlot::new_with(Some(Arc::new(Embeddings::default())));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    let texts = ["example", "orthogonal", "example"];
    let boundary = builder.build(vec![route(&texts, 0.5)], 0.9).await.unwrap();
    assert_eq!(
        boundary.score("hit").await.unwrap(),
        [RouteChoice {
            name: Some("blocked".to_owned()),
            similarity_score: Some(0.5_f64),
        }]
    );
    let above = builder.build(vec![route(&texts, 0.51)], 0.1).await.unwrap();
    assert!(above.score("hit").await.unwrap().is_empty());
    let window = builder
        .build(
            vec![route(&["a", "b", "c", "d", "e", "orthogonal"], 1.0)],
            0.1,
        )
        .await
        .unwrap();
    assert_eq!(
        window.score("hit").await.unwrap(),
        [RouteChoice {
            name: Some("blocked".to_owned()),
            similarity_score: Some(1.0_f64),
        }]
    );
}

#[tokio::test(start_paused = true)]
async fn semantic_failures() {
    let slot = EmbedderSlot::new_with(Some(Arc::new(Embeddings::default())));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    assert!(matches!(
        builder.build(vec![route(&["missing"], 0.5)], 0.5).await,
        Err(SemanticError::Count {
            expected: 1,
            found: 0
        })
    ));
    assert!(matches!(
        builder.build(vec![route(&["bad"], 0.5)], 0.5).await,
        Err(SemanticError::Vectors(_))
    ));
    assert!(matches!(
        builder.build(vec![route(&["normal"], 0.5)], f64::NAN).await,
        Err(SemanticError::Threshold)
    ));
    let router = builder
        .build(vec![route(&["normal"], 0.5)], 0.5)
        .await
        .unwrap();
    let error = router.score("error").await.unwrap_err();
    assert_eq!(error.to_string(), "semantic guard embedding failed");
    assert!(matches!(
        router.score("stall").await,
        Err(SemanticError::Timeout(_))
    ));
    assert!(matches!(
        router.score("bad").await,
        Err(SemanticError::Vectors(_))
    ));
}

#[tokio::test]
async fn semantic_winner_score() {
    let slot = EmbedderSlot::new_with(Some(Arc::new(Embeddings::default())));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    let mut other = route(&["orthogonal"], 0.1);
    other.name = "other".to_owned();
    let router = builder
        .build(vec![other, route(&["example"], 0.75)], 0.5)
        .await
        .unwrap();
    assert_eq!(
        router.score("orthogonal").await.unwrap(),
        [RouteChoice {
            name: Some("other".to_owned()),
            similarity_score: Some(1.0_f64),
        }]
    );
}

#[tokio::test]
async fn semantic_empty_utterances() {
    let embedder = Arc::new(Embeddings::default());
    let slot = EmbedderSlot::new_with(Some(Arc::<Embeddings>::clone(&embedder)));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    assert!(matches!(
        builder.build(vec![route(&[], f64::INFINITY)], 0.5).await,
        Err(SemanticError::Threshold)
    ));
    let router = builder.build(vec![route(&[], 0.5)], 0.5).await.unwrap();
    assert!(router.score("ordinary text").await.unwrap().is_empty());
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [vec!["test"], vec!["ordinary text"]]
    );
}

struct NoRows;

impl GuardrailRows for NoRows {
    fn create(
        &self,
        _row: NewGuardrailRow,
    ) -> impl Future<Output = Result<GuardrailRow, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }
    fn delete(&self, _id: &str) -> impl Future<Output = Result<(), RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }
    fn update(
        &self,
        _id: &str,
        _row: GuardrailUpdate,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }
    fn find_active(&self) -> impl Future<Output = Result<Vec<GuardrailRow>, RowsError>> + Send {
        ready(Ok(Vec::new()))
    }
    fn find_by_id(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Ok(None))
    }
    fn find_by_name(
        &self,
        _name: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Ok(None))
    }
}

impl SecretLookup for NoRows {
    fn get_secret_str(&self, name: &str) -> Option<SecretString> {
        match name {
            "PRESIDIO_ANALYZER_API_BASE" | "PRESIDIO_ANONYMIZER_API_BASE" => {
                Some(SecretString::from("https://example.test"))
            }
            _ => None,
        }
    }
}

fn ports() -> ClassPorts {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    ClassPorts {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        secrets: Arc::new(NoRows),
        presidio: presidio_runtime::Settings::default(),
        xecguard: xecguard_runtime::Settings::default(),
        embedder: EmbedderSlot::new(),
        tool_cache: Arc::new(DualLocalCache::new(
            None,
            None,
            &local_ttl_cache::Settings::default(),
            Arc::new(|| 0.0_f64),
            Diagnostics {
                redactor: Arc::new(redactor),
                emit: Arc::new(|_event| {}),
            },
        )),
    }
}

fn runtime(ports: &ClassPorts) -> Arc<GuardrailRuntime<NoRows>> {
    let mut store = ToolPolicyRegistry {
        input_policies: BTreeMap::new(),
        output_policies: BTreeMap::new(),
        blocked_tools_by_permission: BTreeMap::new(),
        initialized: true,
    };
    store
        .input_policies
        .insert("delete".to_owned(), ToolInputPolicy::Blocked);
    let factories = GuardrailFactories::new(
        Arc::new(StoreToolPolicies {
            registry: Arc::new(Mutex::new(store)),
        }),
        Arc::new(AuthToolNames::new().unwrap()),
    )
    .with_hooks(HookPorts {
        secrets: Arc::clone(&ports.secrets),
        environment: Arc::new(BTreeMap::<String, String>::new()),
        router_present: true,
        slot: Arc::new(JwtSignerSlot::new()),
        registered: Arc::default(),
        client: ports.client.client.clone(),
    });
    let handler = InMemoryGuardrailHandler::new(
        factories,
        Box::new(BTreeMap::<String, String>::new()),
        HandlerSettings::default(),
    );
    Arc::new(GuardrailRuntime::new(
        handler,
        GuardrailRegistry::new(NoRows),
    ))
}

const PERMISSION: &str = r#"{"guardrail":"tool_permission","mode":["pre_call","post_call"],"default_on":true,"run_in_parallel":true,"scan_raw_request":true}"#;
const POLICY: &str = r#"{"guardrail":"tool_policy","mode":"pre_call"}"#;

fn row(id: &str, params: &str) -> Guardrail {
    let name = format!("guard-{id}");
    Guardrail {
        guardrail_id: Some(id.to_owned()),
        guardrail_name: name,
        litellm_params: decode_litellm_params(params.as_bytes()).unwrap(),
        guardrail_info: None,
        policy_template: None,
        created_at: None,
        updated_at: None,
        team_id: None,
    }
}

async fn install(runtime: &GuardrailRuntime<NoRows>, id: &str, params: &str) {
    runtime
        .handler()
        .write()
        .await
        .initialize_guardrail(row(id, params), GuardrailDefinitionLocation::Config)
        .unwrap();
}

#[tokio::test]
async fn classes_refresh() {
    let settings = ports();
    let held = runtime(&settings);
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), settings).unwrap());
    let source = classes.callbacks();
    assert!(source.callbacks().await.is_empty());
    install(&held, "one", PERMISSION).await;
    let first = classes.live("one").await.unwrap();
    let again = classes.by_name("guard-one").await.unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(
        source.callbacks().await[0].class_name(),
        "ToolPermissionGuardrail"
    );
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("one", POLICY), GuardrailDefinitionLocation::Db)
        .unwrap();
    let second = classes.live("one").await.unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(
        source.callbacks().await[0].class_name(),
        "ToolPolicyGuardrail"
    );
    held.handler()
        .write()
        .await
        .delete_in_memory_guardrail("one");
    assert!(source.callbacks().await.is_empty());
    assert!(classes.live("one").await.is_none());
    install(&held, "one", POLICY).await;
    assert!(!Arc::ptr_eq(&second, &classes.live("one").await.unwrap()));
}

#[tokio::test]
async fn classes_presidio_siblings() {
    let settings = ports();
    let held = runtime(&settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
    )
    .await;
    install(&held, "other", POLICY).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let source = classes.callbacks();
    let listed = source.callbacks().await;
    assert_eq!(
        listed
            .iter()
            .map(|item| item.guardrail().unwrap().guardrail_name().unwrap())
            .collect::<Vec<_>>(),
        ["guard-pii", "guard-other", "guard-pii", "guard-pii"]
    );
    assert!(!Arc::ptr_eq(&listed[2], &listed[3]));
    assert!(Arc::ptr_eq(&listed[2], &source.callbacks().await[2]));
    assert!(
        listed[0]
            .guardrail()
            .unwrap()
            .should_run_guardrail(
                &serde_json::from_str(r#"{"guardrails":["guard-pii"]}"#).unwrap(),
                GuardrailEvent::PreCall
            )
            .unwrap()
    );
}

#[tokio::test]
async fn live_policy_blocks() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let policy = classes.live("policy").await.unwrap();
    assert!(policy.overrides().apply_guardrail);
    assert!(!policy.overrides().request.pre_call);
    let mut data = serde_json::from_str(r#"{"user_api_key_request_route":"/v1/responses","tools":[{"type":"custom","name":"delete"}]}"#).unwrap();
    let error = policy
        .apply_guardrail(
            GuardrailApiInputs::default(),
            &mut data,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("delete"));
}

async fn compression_live(settings: &ClassPorts) -> LiveGuardrail {
    let held = runtime(settings);
    install(&held, "marker", POLICY).await;
    let mut callback = held
        .handler()
        .read()
        .await
        .all_callbacks()
        .next()
        .unwrap()
        .base
        .clone();
    callback.settings.guardrail_name = Some("compress".to_owned());
    let marker = GuardrailCallback {
        base: callback,
        spec: CallbackSpec::Compression(CompressionKind::Headroom),
        scoping: CallbackScoping::default(),
    };
    LiveGuardrail::build(&marker, settings).await.unwrap()
}

#[tokio::test]
async fn live_compression_defaults() {
    let settings = ports();
    let live = compression_live(&settings).await;
    assert_eq!(live.overrides(), HookOverrides::default());
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"texts":["original"]}"#).unwrap();
    assert_eq!(
        live.apply_guardrail(
            inputs.clone(),
            &mut BTreeMap::new(),
            GuardrailInputType::Request,
            None
        )
        .await
        .unwrap(),
        inputs
    );
}

#[tokio::test]
async fn live_default_hooks() {
    let live = compression_live(&ports()).await;
    let mut data = BTreeMap::new();
    live.moderation(&mut data, "acompletion").unwrap();
    assert!(data.is_empty());
    let error = ProxyHookError::Other("original".to_owned());
    assert!(
        live.post_call_failure(&mut data, &error, None)
            .unwrap()
            .is_none()
    );
    let response = serde_json::from_str(r#"{"ok":true}"#).unwrap();
    assert!(live.response_headers(&data, &response).unwrap().is_empty());
}

#[tokio::test]
async fn live_hide_secrets_error() {
    let held = runtime(&ports());
    let error = held
        .handler()
        .write()
        .await
        .initialize_guardrail(
            row("hide", r#"{"guardrail":"hide-secrets","mode":"pre_call"}"#),
            GuardrailDefinitionLocation::Config,
        )
        .unwrap_err();
    assert!(matches!(error, RegistryError::Enterprise(_)));
    assert_eq!(held.handler().read().await.all_callbacks().count(), 0);
}

#[tokio::test]
async fn callback_gate_and_marker() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "one", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let source = classes.callbacks();
    let listed = source.callbacks().await;
    let callback = &listed[0];
    assert!(callback.overrides().request.pre_call);
    assert!(callback.overrides().streaming.iterator);
    assert!(callback.overrides().post_call.success);
    assert!(!callback.overrides().apply_guardrail);
    let guard = callback.guardrail().unwrap();
    assert!(guard.run_in_parallel());
    assert!(guard.scan_raw_request());
    assert!(guard.event_hook_is_set());
    assert!(!guard.use_native_during_call_hook());
    let mut data = JsonMap::new();
    assert!(
        guard
            .should_run_guardrail(&data, GuardrailEvent::PreCall)
            .unwrap()
    );
    assert!(
        !guard
            .should_run_guardrail(&data, GuardrailEvent::DuringCall)
            .unwrap()
    );
    guard.mark_pre_call_hook_ran(&mut data);
    guard.mark_pre_call_hook_ran(&mut data);
    let markers = data["metadata"]["_pre_call_executed_guardrails"]
        .as_array()
        .unwrap();
    assert_eq!(markers.len(), 1);
    assert!(markers[0].as_str().unwrap().ends_with(":guard-one"));
}

#[tokio::test]
async fn pipeline_own_hooks() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "one", PERMISSION).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let mut data =
        serde_json::from_str(r#"{"tools":[{"type":"function","function":{"name":"denied"}}]}"#)
            .unwrap();
    let key = BTreeMap::new();
    let pre = classes
        .pre_call(OwnPreCall {
            guardrail_name: "guard-one",
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await;
    assert!(matches!(
        pre,
        Err(GuardrailFailure::HttpObject { status: 400, .. })
    ));
    let mut response = Some(serde_json::from_str(r#"{"choices":[{"message":{"tool_calls":[{"id":"id","type":"function","function":{"name":"denied","arguments":"{}"}}]}}]}"#).unwrap());
    let post = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-one",
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await;
    assert!(matches!(
        post,
        Err(GuardrailFailure::GuardrailRaised {
            status_code: 400,
            ..
        })
    ));
}

async fn classes_startup_failure(provider: &str, text: &str) {
    let settings = ports();
    let held = runtime(&settings);
    let params =
        format!(r#"{{"guardrail":"{provider}","mode":"pre_call","credentials":"private-value"}}"#);
    install(&held, "broken", &params).await;
    let Err(failure) = GuardrailClasses::new(held, settings) else {
        panic!("accepted {provider}");
    };
    let message = failure.to_string();
    assert!(message.contains("guard-broken"));
    assert!(message.contains(text));
    assert!(!message.contains("private-value"));
}

#[tokio::test]
async fn classes_startup_conduct() {
    classes_startup_failure("conduct", "conduct-litellm-guard>=0.2.5").await;
}

#[tokio::test]
async fn classes_startup_pillar() {
    classes_startup_failure("pillar", "pillar has no runtime").await;
}

#[tokio::test]
async fn classes_not_built_model_armor() {
    classes_startup_failure("model_armor", "model_armor has no runtime").await;
}

#[tokio::test]
async fn classes_not_built_bedrock() {
    classes_startup_failure("bedrock", "bedrock has no runtime").await;
}

#[tokio::test]
async fn classes_retry_semantic() {
    let settings = ports();
    let held = runtime(&settings);
    let params = concat!(
        r#"{"guardrail":"semantic_guard","mode":"pre_call","embedding_model":"guard-model","#,
        r#""custom_routes":[{"route_name":"alerts","utterances":["example"]}]}"#
    );
    install(&held, "routing", params).await;
    install(&held, "tools", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let source = classes.callbacks();
    let initial = source.callbacks().await;
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].class_name(), "ToolPermissionGuardrail");
    let embedder = Arc::new(Embeddings::default());
    classes
        .embedder()
        .set(Arc::<Embeddings>::clone(&embedder))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    let (left, right) = tokio::join!(classes.live("routing"), classes.by_name("guard-routing"));
    assert!(Arc::ptr_eq(&left.unwrap(), &right.unwrap()));
    let updated = source.callbacks().await;
    assert_eq!(updated.len(), 2);
    assert!(Arc::ptr_eq(&initial[0], &updated[1]));
    assert_eq!(updated[0].class_name(), "SemanticGuardrail");
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [vec!["test"], vec!["example"]]
    );
}

#[tokio::test]
async fn callback_live_permission() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "one", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let source = classes.callbacks();
    let listed = source.callbacks().await;
    let fields = BTreeMap::from([("api_key".to_owned(), JsonData::String("sk-test".to_owned()))]);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let mut data =
        serde_json::from_str(r#"{"tools":[{"type":"function","function":{"name":"denied"}}]}"#)
            .unwrap();
    let result = listed[0]
        .pre_call(&key, &mut data, CallType::Acompletion)
        .await;
    assert!(matches!(
        result,
        Err(ProxyHookError::Http { status: 400, .. })
    ));
    let body = serde_json::from_str(r#"{"choices":[{"message":{"tool_calls":[{"id":"id","type":"function","function":{"name":"denied","arguments":"{}"}}]}}]}"#).unwrap();
    let result_post = listed[0]
        .post_call_success(&mut data, Some(&key), body)
        .await;
    assert!(matches!(
        result_post,
        Err(ProxyHookError::GuardrailRaised { status: 400, .. })
    ));
}

struct NoAssembly;

impl StreamAssembly for NoAssembly {
    type Error = std::io::Error;

    fn is_anthropic_sse_stream(&self, _chunk: &[u8]) -> bool {
        false
    }
    fn stream_chunk_builder(
        &self,
        _chunks: &[Box<RawValue>],
        _messages: Option<&RawValue>,
    ) -> impl Future<Output = Result<Option<ChatModelResponse>, Self::Error>> + Send {
        ready(Err(std::io::Error::other(
            "unexpected chat stream assembly",
        )))
    }
    fn convert_to_streaming(
        &self,
        _response: &ChatModelResponse,
    ) -> Result<Box<RawValue>, Self::Error> {
        Err(std::io::Error::other("unexpected stream conversion"))
    }
    fn assemble_anthropic_sse_stream(
        &self,
        _chunks: &[Vec<u8>],
    ) -> impl Future<Output = Option<ChatModelResponse>> + Send {
        ready(None)
    }
    fn model_response_text(&self, _response: &ChatModelResponse) -> String {
        panic!("unexpected text extraction")
    }
    fn anthropic_sse_chunks(
        &self,
        _response: &ChatModelResponse,
    ) -> Result<Vec<Vec<u8>>, Self::Error> {
        Err(std::io::Error::other("unexpected SSE conversion"))
    }
}

#[tokio::test]
async fn live_presidio_stream() {
    let settings = ports();
    let held = runtime(&settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input"}"#,
    )
    .await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let guard = classes.live("pii").await.unwrap();
    let (writer, input) = mpsc::channel(1);
    let (output, mut reader) = mpsc::channel(1);
    let event = RawValue::from_string(r#"{"type":"response.completed"}"#.to_owned()).unwrap();
    writer.send(Ok(StreamEvent::Other(event))).await.unwrap();
    drop(writer);
    let mut fields = BTreeMap::new();
    let stream = StreamCall::Presidio(PresidioStream {
        data: &mut fields,
        assembly: &NoAssembly,
        input,
        output,
    });
    assert!(guard.streaming_iterator(stream).await.unwrap().is_none());
    let Some(StreamEvent::Other(received)) = reader.recv().await else {
        panic!("expected the original event");
    };
    assert_eq!(received.get(), r#"{"type":"response.completed"}"#);
    assert!(reader.recv().await.is_none());
}

#[tokio::test]
async fn pipeline_registered() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "tools", PERMISSION).await;
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let registered = classes.pipeline().await;
    assert!(registered.find("missing").is_none());
    let tools = registered.find("guard-tools").unwrap();
    assert_eq!(tools.guardrail_name(), Some("guard-tools"));
    assert_eq!(
        tools.guardrail_base().settings.guardrail_name.as_deref(),
        Some("guard-tools")
    );
    assert!(!tools.hook_surface().apply.own_apply_guardrail);
    assert!(tools.hook_surface().post_call.own_success_hook);
    assert!(tools.hook_surface().post_call.own_streaming_iterator_hook);
    assert!(tools.scan_raw_request());
    let policy = registered.find("guard-policy").unwrap();
    assert!(policy.hook_surface().apply.own_apply_guardrail);
    assert!(!policy.hook_surface().post_call.own_success_hook);
    assert!(!policy.scan_raw_request());
    assert!(!policy.messages_cover_full_request());
    assert!(!policy.records_own_information());
    let mut data = serde_json::from_str(r#"{"user_api_key_request_route":"/v1/responses","tools":[{"type":"custom","name":"delete"}]}"#).unwrap();
    let refusal = policy
        .apply_guardrail(
            GuardrailApiInputs::default(),
            &mut data,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap_err();
    assert!(refusal.to_string().contains("delete"));
}

struct VendorSecrets;

impl SecretLookup for VendorSecrets {
    fn get_secret_str(&self, name: &str) -> Option<SecretString> {
        let entries = [
            ("TYPESAFE_API_KEY", "from-lookup"),
            ("VIGIL_GUARD_API_KEY", "from-lookup"),
            ("TYPESAFE_API_BASE", "https://lookup.test/"),
            ("VIGIL_GUARD_URL", "https://lookup.test/"),
        ];
        entries
            .iter()
            .find(|entry| entry.0 == name)
            .map(|entry| SecretString::from(entry.1))
    }
}

#[tokio::test]
async fn classes_typesafe_marker() {
    let mut settings = ports();
    settings.secrets = Arc::new(VendorSecrets);
    let held = runtime(&settings);
    install(
        &held,
        "compact",
        r#"{"guardrail":"typesafe","mode":"pre_call"}"#,
    )
    .await;
    assert!(
        held.handler()
            .read()
            .await
            .all_callbacks()
            .next()
            .unwrap()
            .is_compression()
    );
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let guard = classes.by_name("guard-compact").await.unwrap();
    assert!(matches!(guard.as_ref(), LiveGuardrail::Typesafe(_)));
    assert!(guard.overrides().apply_guardrail);
    assert!(!guard.overrides().request.pre_call);
    assert_eq!(
        classes.callbacks().callbacks().await[0].class_name(),
        "TypeSafeGuardrail"
    );
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"texts":["reply"]}"#).unwrap();
    let result = guard
        .apply_guardrail(
            inputs.clone(),
            &mut BTreeMap::new(),
            GuardrailInputType::Response,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result, inputs);
}

#[tokio::test]
async fn classes_skip_missing_key() {
    let settings = ports();
    let held = runtime(&settings);
    install(
        &held,
        "missing",
        r#"{"guardrail":"typesafe","mode":"pre_call"}"#,
    )
    .await;
    install(
        &held,
        "configured",
        r#"{"guardrail":"typesafe","mode":"pre_call","api_key":"explicit-key"}"#,
    )
    .await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let listed = classes.callbacks().callbacks().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].guardrail().unwrap().guardrail_name(),
        Some("guard-configured")
    );
    assert!(classes.live("missing").await.is_none());
}

async fn live_vigil_credentials_check(id: &str, url: &str, key: &str) {
    let mut settings = ports();
    settings.secrets = Arc::new(VendorSecrets);
    let held = runtime(&settings);
    install(
        &held,
        "fallback",
        r#"{"guardrail":"vigil_guard","mode":"pre_call"}"#,
    )
    .await;
    let configured = concat!(
        r#"{"guardrail":"vigil_guard","mode":"post_call","#,
        r#""api_base":"https://explicit.test","api_key":"explicit-key"}"#
    );
    install(&held, "explicit", configured).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let live = classes.live(id).await.unwrap();
    let LiveGuardrail::VigilGuard(guard) = live.as_ref() else {
        panic!("expected Vigil");
    };
    assert_eq!(guard.settings.api_base.as_str(), url);
    assert_eq!(guard.settings.api_key.expose_secret(), key);
    assert!(live.overrides().apply_guardrail);
    let inputs = GuardrailApiInputs::default();
    let answer = live
        .apply_guardrail(
            inputs.clone(),
            &mut BTreeMap::new(),
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(answer, inputs);
}

#[tokio::test]
async fn live_vigil_credentials_fallback() {
    live_vigil_credentials_check("fallback", "https://lookup.test", "from-lookup").await;
}

#[tokio::test]
async fn live_vigil_credentials_explicit() {
    live_vigil_credentials_check("explicit", "https://explicit.test", "explicit-key").await;
}

#[tokio::test]
async fn classes_changed_info() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "tools", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), settings).unwrap());
    let source = classes.callbacks();
    let first = source.callbacks().await;
    assert!(!first[0].is_base_logger());
    assert!(!first[0].enforces_request_content());
    assert!(!first[0].use_native_lifecycle_hooks());
    let mut updated = row("tools", PERMISSION);
    updated.guardrail_info = Some(serde_json::from_str(r#"{"description":"changed"}"#).unwrap());
    held.handler()
        .write()
        .await
        .update_in_memory_guardrail("tools", updated, GuardrailDefinitionLocation::Db)
        .unwrap();
    let second = source.callbacks().await;
    assert!(!Arc::ptr_eq(&first[0], &second[0]));
    assert!(Arc::ptr_eq(&second[0], &source.callbacks().await[0]));
}
