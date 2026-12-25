#![cfg(test)]

mod compression;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use betterlite_auth::auth_pricing::catalog::PricingCatalog;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_auth::current_spend::BUDGET_UNVERIFIABLE_DETAIL;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_codecs::response::build_response_id;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::{PolicyRegistry, PolicySource};
use betterlite_policy::values::{Policy, PolicyAttachment};
use betterlite_router::auto_router_compression::Context;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use self::support::{
    BLOCKED_DETAIL, BlockingGuardrail, NoTenantAlerts, OverBudgetTag, SettledCatalog, SpendAnswer,
    TestKey, data, install_pre_call, key, register, router, server_state,
};
use super::adapters::{ProxyPreCallHooks, hook_call_type, hook_failure};
use super::budgets::{TagBudgetChecks, TagReads};
use super::compression::RequestGuardrails;
use super::merge::ModelGuardrailMerge;
use super::retrieval::RetrievalAttach;
use super::{PreCallHookPorts, pre_call_hook_ports};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_slots::model_guardrails::DeploymentGuardrails as _;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::ports::{
    GuardrailMerge as _, PreCallHooks as _, RetrievalPipelines as _, TagBudgets,
};
use crate::pre_call::rewrites::RequestModel;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::hook_ports::deployments::RouterGuardrails;
use crate::proxy_logging::testing;
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;

const GUARDED: &str = r#"{"model_name":"g","litellm_params":{"model":"openai/up","guardrails":["model-guard"]},"model_info":{"id":"dep-1"}}"#;
const PLAIN: &str = r#"{"model_name":"plain","litellm_params":{"model":"openai/plain"},"model_info":{"id":"dep-2"}}"#;

fn fresh_ports(tasks: &TaskTracker) -> PreCallHookPorts<TestKey> {
    pre_call_hook_ports::<TestKey>(&server_state(), tasks, RequestGuardrails::default())
}

#[tokio::test]
async fn fresh_ports_pass_request_body() {
    let tasks = TaskTracker::new();
    let ports = fresh_ports(&tasks);
    let caller = key(r#"{"api_key":"key-1"}"#);
    let body = r#"{"model":"g","messages":[{"role":"user","content":"hello"}]}"#;

    let hooked = ports
        .hooks
        .pre_call_hook(&caller, data(body), RouteType::Completion, false)
        .await
        .expect("no installed pre-call hook passes the request through");
    assert_eq!(hooked, data(body));
    assert_eq!(
        ports.guardrail_merge.merge(data(body), None).await,
        data(body)
    );
    let mut armed = data(body);
    ports.compression.arm(&mut armed).await;
    assert_eq!(armed, data(body));
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn tag_budgets_without_database() {
    let tasks = TaskTracker::new();
    let ports = fresh_ports(&tasks);
    let caller = key(r#"{"api_key":"key-1"}"#);
    let discovery = ports
        .tag_budgets
        .skips_budget("/v1/models", &RequestModel::Absent);
    assert!(discovery.await);
    let chat = ports
        .tag_budgets
        .skips_budget("/chat/completions", &RequestModel::Absent);
    assert!(!chat.await);
    ports
        .tag_budgets
        .check_tags(&[String::from("over")], &caller)
        .await
        .expect("a proxy without a database checks no tag budget");
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn fresh_retrieval_attaches_none() {
    let tasks = TaskTracker::new();
    let ports = fresh_ports(&tasks);
    let caller = key(r#"{"api_key":"key-1"}"#);
    let response_id = build_response_id(Some("openai"), Some("dep-1"), "resp_x");
    let retrieval = format!(r#"{{"response_id":"{response_id}"}}"#);
    let mut retrieved = data(&retrieval);
    ports.retrieval.attach(&mut retrieved, &caller).await;
    assert_eq!(retrieved, data(&retrieval));
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn guardrail_blocks_skip_bypasses() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let _hook = install_pre_call(&harness.logging);
    register(&harness.logging, Arc::new(BlockingGuardrail));
    let hooks = ProxyPreCallHooks {
        context: Arc::new(Mutex::new(Ok(Context::default()))),
        logging: Arc::clone(&harness.logging),
    };
    let caller = key(r#"{"api_key":"key-1"}"#);
    let body = r#"{"model":"g","messages":[{"role":"user","content":"hello"}]}"#;

    let blocked = hooks
        .pre_call_hook(&caller, data(body), RouteType::Completion, false)
        .await
        .expect_err("the guardrail blocks the full walk");
    assert_eq!(
        blocked,
        PreCallFailure::Http {
            status: 400_u16,
            detail: JsonValue::String(BLOCKED_DETAIL.to_owned()),
        }
    );
    let skipped = hooks
        .pre_call_hook(&caller, data(body), RouteType::Completion, true)
        .await
        .expect("the skip flag walks past the guardrail");
    assert_eq!(skipped, data(body));
}

#[rstest]
#[case::completion(RouteType::Completion)]
#[case::aget_responses(RouteType::GetResponses)]
#[tokio::test]
async fn local_rate_limit_is_limited(#[case] route_type: RouteType) {
    let harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let (proxy_hook, endpoint_hook) = {
        let installed = harness
            .logging
            .limiter
            .get()
            .expect("the v3 limiter is installed");
        (
            Arc::clone(&installed.callbacks.proxy_hook),
            Arc::clone(&installed.callbacks.endpoint_hook),
        )
    };
    let hook = install_pre_call(&harness.logging);
    hook.set_endpoint_pre_call_hook(endpoint_hook);
    register(&harness.logging, proxy_hook);
    let hooks = ProxyPreCallHooks {
        context: Arc::new(Mutex::new(Ok(Context::default()))),
        logging: Arc::clone(&harness.logging),
    };
    let caller = key(r#"{"api_key":"key-1","rpm_limit":1,"tpm_limit":100}"#);
    let first = r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#;
    let second = r#"{"model":"gpt-test","litellm_call_id":"call-2","max_tokens":10}"#;

    let _admitted = hooks
        .pre_call_hook(&caller, data(first), route_type, false)
        .await
        .expect("the first call passes the limiter");
    let refused = hooks
        .pre_call_hook(&caller, data(second), route_type, false)
        .await
        .expect_err("the second call is over the key's rpm limit");
    let PreCallFailure::RateLimited(limited) = refused else {
        panic!("the limiter's 429 comes back rate limited");
    };
    assert!(!limited.message.is_empty());
}

#[test]
fn route_type_call_types() {
    assert_eq!(
        hook_call_type(RouteType::Completion),
        HookCallType::Known(CallType::Acompletion)
    );
    assert_eq!(
        hook_call_type(RouteType::Responses),
        HookCallType::Known(CallType::Aresponses)
    );
    assert_eq!(
        hook_call_type(RouteType::GetResponses),
        HookCallType::Unlisted("aget_responses")
    );
}

fn exception(code: i64, headers: &[(&str, &str)]) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("the hook refused the request"),
        error_type: String::from("rate_limit_error"),
        param: None,
        code: ExceptionCode::Status(code),
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[test]
fn proxy_429_is_rate_limited() {
    let limited = hook_failure(ProxyHookError::Proxy(Box::new(exception(
        429_i64,
        &[("retry-after", "7")],
    ))));
    let PreCallFailure::RateLimited(error) = limited else {
        panic!("a 429 proxy exception is a rate limit");
    };
    assert_eq!(error.message, "the hook refused the request");
    let retry = error
        .headers
        .as_ref()
        .and_then(|headers| headers.get("retry-after"))
        .and_then(|value| value.to_str().ok());
    assert_eq!(retry, Some("7"));
}

#[test]
fn bad_429_header_stays_proxy() {
    let raised = exception(429_i64, &[("bad header", "7")]);
    let kept = hook_failure(ProxyHookError::Proxy(Box::new(raised.clone())));
    assert_eq!(kept, PreCallFailure::Proxy(Box::new(raised)));
}

#[test]
fn hook_errors_keep_their_status() {
    let other = exception(400_i64, &[]);
    assert_eq!(
        hook_failure(ProxyHookError::Proxy(Box::new(other.clone()))),
        PreCallFailure::Proxy(Box::new(other))
    );
    assert_eq!(
        hook_failure(ProxyHookError::Http {
            status: 403_u16,
            detail: String::from("forbidden"),
        }),
        PreCallFailure::Http {
            status: 403_u16,
            detail: JsonValue::String(String::from("forbidden")),
        }
    );
    assert_eq!(
        hook_failure(ProxyHookError::GuardrailRaised {
            message: String::from("the guardrail raised"),
            guardrail_name: Some(String::from("g1")),
            status: 400_u16,
            blocked_content: true,
        }),
        PreCallFailure::Http {
            status: 400_u16,
            detail: JsonValue::String(String::from("the guardrail raised")),
        }
    );
}

#[rstest]
#[case::other(
    ProxyHookError::Other(String::from("the hook broke")),
    "the hook broke"
)]
#[case::rejected(
    ProxyHookError::RejectedRequest { message: String::from("not today"), model: String::from("g") },
    "not today"
)]
fn plain_raise_is_500(#[case] raised: ProxyHookError, #[case] message: &str) {
    let PreCallFailure::Proxy(failure) = hook_failure(raised) else {
        panic!("a plain raise is a proxy exception");
    };
    assert_eq!(failure.message, message);
    assert_eq!(failure.code, "500");
    assert_eq!(failure.error_type, "internal_server_error");
    assert_eq!(failure.param, None);
}

fn guarded_merge() -> ModelGuardrailMerge {
    ModelGuardrailMerge {
        router: Arc::new(RouterHandle::new(Some(router(&[GUARDED, PLAIN])))),
    }
}

#[tokio::test]
async fn model_guardrail_joins_data() {
    let merge = guarded_merge();
    let requested = data(r#"{"model":"g","metadata":{"guardrails":["request-guard"]}}"#);
    assert_eq!(
        merge.merge(requested, None).await,
        data(r#"{"model":"g","metadata":{"guardrails":["request-guard","model-guard"]}}"#)
    );
    assert_eq!(
        merge.merge(data(r#"{"model":"plain"}"#), Some("g")).await,
        data(r#"{"model":"plain","metadata":{"guardrails":["model-guard"]}}"#)
    );
    assert_eq!(
        merge.merge(data(r#"{"model":"plain"}"#), None).await,
        data(r#"{"model":"plain"}"#)
    );
}

#[tokio::test]
async fn merge_ignores_client_model_id() {
    let spoofed = r#"{"model":"plain","metadata":{"model_info":{"id":"dep-1"}}}"#;
    assert_eq!(
        guarded_merge().merge(data(spoofed), None).await,
        data(spoofed)
    );
}

#[tokio::test]
async fn merge_keeps_data_unmerged() {
    let empty = ModelGuardrailMerge {
        router: Arc::new(RouterHandle::default()),
    };
    assert_eq!(
        empty.merge(data(r#"{"model":"g"}"#), None).await,
        data(r#"{"model":"g"}"#)
    );
    let text = r#"{"model":"g","metadata":"not an object"}"#;
    assert_eq!(guarded_merge().merge(data(text), None).await, data(text));
}

#[test]
fn router_answers_guardrails() {
    let deployments = RouterGuardrails {
        router: Arc::new(RouterHandle::new(Some(router(&[GUARDED, PLAIN])))),
    };
    let found = deployments
        .get_deployment("dep-1")
        .expect("the guarded deployment is in the router");
    assert_eq!(
        found.guardrails,
        Some(JsonValue::Array(vec![JsonValue::String(String::from(
            "model-guard"
        ))]))
    );
    assert!(deployments.get_deployment("missing").is_none());
    let plain = deployments.get_model_list("plain", None);
    assert_eq!(plain.len(), 1_usize);
    assert_eq!(
        plain
            .first()
            .and_then(|deployment| deployment.guardrails.clone()),
        None
    );
    assert!(deployments.get_model_list("unknown", None).is_empty());
}

fn tag_checks(database: bool, reader: SpendAnswer, catalog: SettledCatalog) -> TagBudgetChecks {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let cache: Arc<dyn TagBudgetCache> = harness.logging.user_api_key_cache();
    let pricing: Arc<dyn PricingCatalog> = Arc::new(catalog);
    TagBudgetChecks {
        database,
        reads: Some(TagReads {
            catalog: pricing,
            cache,
            tags: Arc::new(OverBudgetTag::default()),
            reader: Arc::new(reader),
            alerts: Arc::new(NoTenantAlerts),
        }),
    }
}

fn over() -> Vec<String> {
    vec![String::from("over")]
}

#[tokio::test]
async fn tag_over_budget_is_exceeded() {
    let checks = tag_checks(
        true,
        SpendAnswer::Spent(Decimal::from(20_i64)),
        SettledCatalog::default(),
    );
    let caller = key(r#"{"api_key":"key-1"}"#);
    let refused = checks
        .check_tags(&over(), &caller)
        .await
        .expect_err("the tag is over its budget");
    let PreCallFailure::Proxy(exceeded) = refused else {
        panic!("a budget denial is a proxy exception");
    };
    assert_eq!(exceeded.error_type, "budget_exceeded");
    assert_eq!(exceeded.param, None);
    assert_eq!(exceeded.code, "422");
    assert!(
        exceeded.message.contains("Tag=over"),
        "{}",
        exceeded.message
    );
    checks
        .check_tags(&[String::from("unbudgeted")], &caller)
        .await
        .expect("a tag without a budget row passes");
}

#[tokio::test]
async fn tag_at_budget_or_offline_ok() {
    let caller = key(r#"{"api_key":"key-1"}"#);
    let within = tag_checks(
        true,
        SpendAnswer::Spent(Decimal::TEN),
        SettledCatalog::default(),
    );
    within
        .check_tags(&over(), &caller)
        .await
        .expect("a spend at the budget passes");
    let offline = tag_checks(
        false,
        SpendAnswer::Spent(Decimal::from(20_i64)),
        SettledCatalog::default(),
    );
    offline
        .check_tags(&over(), &caller)
        .await
        .expect("without a database the tag budget is not checked");
}

#[tokio::test]
async fn tag_failures_keep_status() {
    let caller = key(r#"{"api_key":"key-1"}"#);
    let unverifiable = tag_checks(true, SpendAnswer::Unverifiable, SettledCatalog::default())
        .check_tags(&over(), &caller)
        .await
        .expect_err("an unverifiable spend fails closed");
    let detail = JsonMap::from_iter([(
        String::from("error"),
        JsonValue::String(BUDGET_UNVERIFIABLE_DETAIL.to_owned()),
    )]);
    assert_eq!(
        unverifiable,
        PreCallFailure::Http {
            status: 503_u16,
            detail: JsonValue::Object(detail),
        }
    );
    let broken = tag_checks(true, SpendAnswer::Broken, SettledCatalog::default())
        .check_tags(&over(), &caller)
        .await
        .expect_err("a broken spend read raises");
    let PreCallFailure::Proxy(raised) = broken else {
        panic!("a broken spend read is a proxy exception");
    };
    assert_eq!(raised.code, "500");
    assert_eq!(raised.message, "the spend counter read failed");
    let unwired = TagBudgetChecks {
        database: true,
        reads: None,
    };
    let PreCallFailure::Proxy(missing) = unwired
        .check_tags(&over(), &caller)
        .await
        .expect_err("no auth collaborators cannot check a tag")
    else {
        panic!("the missing collaborators are a proxy exception");
    };
    assert_eq!(missing.code, "500");
}

#[tokio::test]
async fn zero_cost_skips_tag_budget() {
    let catalog = SettledCatalog::default();
    catalog.verdicts.record("free", true);
    let checks = tag_checks(true, SpendAnswer::Unverifiable, catalog);
    let free = RequestModel::One(String::from("free"));
    let paid = RequestModel::One(String::from("paid"));
    let both = RequestModel::Many(vec![String::from("free"), String::from("free")]);
    assert!(TagBudgets::<TestKey>::skips_budget(&checks, "/chat/completions", &free).await);
    assert!(TagBudgets::<TestKey>::skips_budget(&checks, "/chat/completions", &both).await);
    assert!(!TagBudgets::<TestKey>::skips_budget(&checks, "/chat/completions", &paid).await);
    assert!(
        !TagBudgets::<TestKey>::skips_budget(&checks, "/chat/completions", &RequestModel::Absent)
            .await
    );
    let unwired = TagBudgetChecks {
        database: true,
        reads: None,
    };
    assert!(!TagBudgets::<TestKey>::skips_budget(&unwired, "/chat/completions", &free).await);
    assert!(TagBudgets::<TestKey>::skips_budget(&unwired, "/v1/models", &free).await);
}

fn post_call_policy(guardrail: &str) -> Policy {
    let wire =
        format!(r#"{{"pipeline":{{"mode":"post_call","steps":[{{"guardrail":"{guardrail}"}}]}}}}"#);
    serde_json::from_str(&wire).expect("the policy parses")
}

fn attachment(wire: &str) -> PolicyAttachment {
    serde_json::from_str(wire).expect("the attachment parses")
}

fn retrieval_attach() -> RetrievalAttach {
    let mut policies = PolicyRegistry::default();
    for (name, guardrail) in [
        ("by-key", "key-guard"),
        ("by-team", "team-guard"),
        ("by-tag", "tag-guard"),
    ] {
        policies.add_policy(name, post_call_policy(guardrail), PolicySource::Config);
    }
    let mut attachments = AttachmentRegistry::default();
    attachments.load_attachments(vec![
        attachment(r#"{"policy":"by-key","scope":null,"keys":["key-a"]}"#),
        attachment(r#"{"policy":"by-team","scope":null,"teams":["team-a"]}"#),
        attachment(r#"{"policy":"by-tag","scope":null,"tags":["prod"]}"#),
    ]);
    RetrievalAttach {
        views: Arc::new(RouterViews {
            handle: Arc::new(RouterHandle::new(Some(router(&[GUARDED])))),
        }),
        policies: Arc::new(Mutex::new(policies)),
        attachments: Arc::new(Mutex::new(attachments)),
    }
}

fn applied_policies(retrieved: &JsonMap) -> BTreeSet<String> {
    retrieved
        .get("metadata")
        .and_then(|metadata| metadata.get("applied_policies"))
        .and_then(JsonValue::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn retrieval_gets_pipelines() {
    let attach = retrieval_attach();
    let caller = key(r#"{"api_key":"key-1","key_alias":"key-a","team_alias":"team-a"}"#);
    let response_id = build_response_id(Some("openai"), Some("dep-1"), "resp_x");
    let mut retrieved = data(&format!(
        r#"{{"response_id":"{response_id}","tags":["prod"]}}"#
    ));
    attach.attach(&mut retrieved, &caller).await;

    let expected = BTreeSet::from(["by-key", "by-tag", "by-team"].map(String::from));
    assert_eq!(applied_policies(&retrieved), expected);
    let pipelines = retrieved
        .get("metadata")
        .and_then(|metadata| metadata.get("_guardrail_pipelines"))
        .and_then(JsonValue::as_array)
        .map(Vec::len);
    assert_eq!(pipelines, Some(3_usize));
    assert_eq!(
        retrieved.get("response_id"),
        Some(&JsonValue::String(response_id))
    );
    assert_eq!(
        retrieved.get("tags"),
        Some(&JsonValue::Array(vec![JsonValue::String(String::from(
            "prod"
        ))]))
    );
}

#[tokio::test]
async fn unmatched_retrieval_is_bare() {
    let attach = retrieval_attach();
    let caller = key(r#"{"api_key":"key-2"}"#);
    let response_id = build_response_id(Some("openai"), Some("dep-1"), "resp_x");
    let mut retrieved = data(&format!(r#"{{"response_id":"{response_id}"}}"#));
    attach.attach(&mut retrieved, &caller).await;
    assert_eq!(
        retrieved,
        data(&format!(
            r#"{{"response_id":"{response_id}","metadata":{{}}}}"#
        ))
    );
}
