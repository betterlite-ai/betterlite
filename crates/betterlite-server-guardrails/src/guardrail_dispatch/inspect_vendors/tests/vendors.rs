use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

use super::fixtures::{self, Fixture};
use super::test_ports::{env_ports, key, live, live_with, one_mode, sample_inputs, texts};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, STREAM_DATA, chunk_items, detail_text, map_text, object,
    response_content, run_stream, value,
};

const PANW_ALLOW: &str = r#"{"action":"allow","category":"benign","scan_id":"scan-1"}"#;
const PANW_BLOCK: &str = r#"{"action":"block","category":"injection","scan_id":"scan-3"}"#;
const PANW_BLOCK_MASKED: &str = r#"{"action":"block","category":"pii","scan_id":"scan-2","prompt_masked_data":{"data":"MASKED"}}"#;

fn gate_base(mode: &str, default_on: bool) -> GuardrailBase {
    let mut settings = GuardrailSettings::default();
    settings.guardrail_name = Some("guard-panw".to_owned());
    settings.event_hook = Some(one_mode(mode));
    settings.default_on = default_on;
    GuardrailBase::new(settings, false).unwrap()
}

#[tokio::test]
async fn inspect_cisco_builds_class_name_and_overrides() {
    let (live, _base) = live(
        "cisco",
        r#"{"guardrail":"cisco_ai_defense","mode":"pre_call","api_key":"cisco-key"}"#,
    )
    .await;
    assert_eq!(
        live.overrides(),
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: true,
            },
            post_call: PostCallHooks {
                success: true,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    );
    let LiveGuardrail::Vendor(hook) = &live else {
        panic!("cisco did not build as a vendor hook");
    };
    assert_eq!(hook.class_name(), "CiscoAIDefenseGuardrail");
}

#[tokio::test]
async fn inspect_panw_builds_class_name_and_overrides() {
    let (live, _base) = live(
        "panw",
        r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"panw-key"}"#,
    )
    .await;
    assert_eq!(
        live.overrides(),
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: true,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    );
    let LiveGuardrail::Vendor(hook) = &live else {
        panic!("panw did not build as a vendor hook");
    };
    assert_eq!(hook.class_name(), "PanwPrismaAirsHandler");
}

#[tokio::test]
async fn inspect_purview_builds_class_name_and_overrides() {
    let (live, _base) = live(
        "purview",
        r#"{"guardrail":"microsoft_purview","mode":"pre_call","tenant_id":"tenant-1","client_id":"client-1","client_secret":"secret-1","timeout":5.0}"#,
    )
    .await;
    assert_eq!(
        live.overrides(),
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: true,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    );
    let LiveGuardrail::Vendor(hook) = &live else {
        panic!("purview did not build as a vendor hook");
    };
    assert_eq!(hook.class_name(), "MicrosoftPurviewDLPGuardrail");
}

#[tokio::test]
async fn inspect_straiker_builds_class_name_and_overrides() {
    let (live, _base) = live(
        "straiker",
        r#"{"guardrail":"straiker","mode":"pre_call","api_key":"sk_live_test"}"#,
    )
    .await;
    assert_eq!(
        live.overrides(),
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: false,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: false,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: false,
            },
        }
    );
    let LiveGuardrail::Vendor(hook) = &live else {
        panic!("straiker did not build as a vendor hook");
    };
    assert_eq!(hook.class_name(), "StraikerGuardrail");
}

#[tokio::test]
async fn inspect_cisco_pre_call_reads_environment_key_and_allows_clean_prompt() {
    let fixture = fixtures::serve_cisco(200, r#"{"is_safe":true}"#).await;
    let settings = env_ports(&[("CISCO_AI_DEFENSE_API_KEY", "env-key")]);
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"pre_call","default_on":true,"api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live_with(settings, "cisco-env", &params).await;
    let mut data = object(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello"}]}"#);
    let before = data.clone();
    let outcome = live
        .pre_call(&key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let PreCallOutcome::Data(returned) = outcome else {
        panic!("cisco pre_call did not return the request data");
    };
    assert_eq!(returned.get("messages"), before.get("messages"));
    let seen = fixture.recorded();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/api/v1/inspect/chat");
    assert_eq!(
        seen[0]
            .headers
            .get("x-cisco-ai-defense-api-key")
            .and_then(|value| value.to_str().ok()),
        Some("env-key")
    );
    assert!(seen[0].body.contains("hello"));
}

#[tokio::test]
async fn inspect_cisco_pre_call_blocks_flagged_prompt() {
    let fixture = fixtures::serve_cisco(
        200,
        r#"{"is_safe":false,"action":"block","classifications":["PII"],"severity":"high","explanation":"flagged"}"#,
    )
    .await;
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"pre_call","default_on":true,"api_key":"cisco-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live("cisco-block", &params).await;
    let mut data = object(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"secret"}]}"#);
    let result = live.pre_call(&key("{}"), &mut data, "completion").await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = result else {
        panic!("cisco pre_call did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Blocked by Cisco AI Defense Guardrail")
    );
    assert_eq!(
        detail_text(&detail, "message"),
        Some("Blocked by Cisco AI Defense Guardrail")
    );
    assert_eq!(detail_text(&detail, "provider"), Some("cisco_ai_defense"));
    assert_eq!(detail_text(&detail, "guardrail"), Some("guard-cisco-block"));
    assert_eq!(detail_text(&detail, "action"), Some("block"));
    assert_eq!(
        detail.get("classifications"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "PII".to_owned()
        )]))
    );
    let seen = fixture.recorded();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0]
            .headers
            .get("x-cisco-ai-defense-api-key")
            .and_then(|value| value.to_str().ok()),
        Some("cisco-key")
    );
    assert!(seen[0].body.contains("secret"));
}

#[tokio::test]
async fn inspect_cisco_moderation_blocks_flagged_prompt() {
    let fixture = fixtures::serve_cisco(200, r#"{"action":"block"}"#).await;
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"during_call","default_on":true,"api_key":"cisco-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live("cisco-mod", &params).await;
    let mut data = object(CHAT_DATA);
    let result = live
        .moderation(Some(&key("{}")), &mut data, "completion")
        .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = result else {
        panic!("cisco moderation did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    assert_eq!(detail_text(&detail, "guardrail"), Some("guard-cisco-mod"));
    assert_eq!(fixture.recorded().len(), 1);
}

#[tokio::test]
async fn inspect_cisco_post_call_success_sanitizes_response() {
    let fixture = fixtures::serve_cisco(
        200,
        r#"{"action":"sanitize","sanitized_text":"[REDACTED]"}"#,
    )
    .await;
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"post_call","default_on":true,"api_key":"cisco-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live("cisco-post", &params).await;
    let mut data = object(r#"{"messages":[{"role":"user","content":"hi"}]}"#);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(None, &mut data, Some(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response_content(&returned).as_deref(), Some("[REDACTED]"));
    assert_eq!(response_content(&response).as_deref(), Some("[REDACTED]"));
    let seen = fixture.recorded();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/api/v1/inspect/chat");
    assert!(seen[0].body.contains("there"));
}

#[tokio::test]
async fn inspect_cisco_streaming_blocks_flagged_chunk() {
    let fixture = fixtures::serve_cisco(200, r#"{"action":"block"}"#).await;
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"post_call","default_on":true,"api_key":"cisco-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live("cisco-stream-block", &params).await;
    let key = BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )]);
    let mut data = object(STREAM_DATA);
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    outcome.unwrap();
    let expected = cisco_blocked_stream("guard-cisco-stream-block");
    assert_eq!(collected, vec![StreamItem::Bytes(expected)]);
    let seen = fixture.recorded();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/api/v1/inspect/chat");
    assert!(seen[0].body.contains("hello"));
}

#[tokio::test]
async fn inspect_cisco_streaming_allows_clean_chunks() {
    let fixture = fixtures::serve_cisco(200, r#"{"action":"allow"}"#).await;
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"post_call","default_on":true,"api_key":"cisco-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live("cisco-stream-allow", &params).await;
    let key = BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )]);
    let mut data = object(STREAM_DATA);
    let items = chunk_items();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items.clone()).await;
    outcome.unwrap();
    assert_eq!(collected, items);
    assert_eq!(fixture.recorded().len(), 1);
}

#[tokio::test]
async fn inspect_cisco_streaming_passes_raw_bytes_through() {
    let fixture = fixtures::serve_cisco(200, r#"{"action":"block"}"#).await;
    let params = format!(
        r#"{{"guardrail":"cisco_ai_defense","mode":"post_call","default_on":true,"api_key":"cisco-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live("cisco-stream-bytes", &params).await;
    let key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let raw = StreamItem::Bytes(b"data: x\n\n".to_vec());
    let (outcome, collected) = run_stream(&live, &key, &mut data, vec![raw.clone()]).await;
    outcome.unwrap();
    assert_eq!(collected, vec![raw]);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn inspect_panw_should_run_follows_class_gate_and_mcp_compatibility() {
    let (live, _base) = live(
        "panw-gate",
        r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"panw-key"}"#,
    )
    .await;
    let pre_call = gate_base("pre_call", true);
    assert!(
        live.should_run_guardrail(&pre_call, &Object::new(), GuardrailEventHooks::PreCall)
            .unwrap()
    );
    assert!(
        live.should_run_guardrail(&pre_call, &Object::new(), GuardrailEventHooks::PreMcpCall)
            .unwrap()
    );
    assert!(
        !live
            .should_run_guardrail(&pre_call, &Object::new(), GuardrailEventHooks::PostCall)
            .unwrap()
    );
    assert!(
        !live
            .should_run_guardrail(
                &pre_call,
                &Object::new(),
                GuardrailEventHooks::DuringMcpCall
            )
            .unwrap()
    );
    let pre_mcp = gate_base("pre_mcp_call", true);
    assert!(
        live.should_run_guardrail(&pre_mcp, &Object::new(), GuardrailEventHooks::PreMcpCall)
            .unwrap()
    );
    assert!(
        !live
            .should_run_guardrail(&pre_mcp, &Object::new(), GuardrailEventHooks::PreCall)
            .unwrap()
    );
    let disabled = gate_base("pre_call", false);
    assert!(
        !live
            .should_run_guardrail(&disabled, &Object::new(), GuardrailEventHooks::PreCall)
            .unwrap()
    );
}

#[tokio::test]
async fn inspect_panw_apply_allows_clean_prompt() {
    let fixture = fixtures::serve_panw(200, PANW_ALLOW).await;
    let params = format!(
        r#"{{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"panw-key","api_base":"{}","profile_name":"profile-1"}}"#,
        fixture.base
    );
    let (live, _base) = live("panw-allow", &params).await;
    let inputs = sample_inputs();
    let mut data = Object::new();
    let returned = live
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(returned, inputs);
    let seen = fixture.recorded();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/scan/sync/request");
    assert_eq!(
        seen[0]
            .headers
            .get("x-pan-token")
            .and_then(|value| value.to_str().ok()),
        Some("panw-key")
    );
    assert!(seen[0].body.contains("scan me"));
    assert!(seen[0].body.contains("profile-1"));
}

#[tokio::test]
async fn inspect_panw_apply_blocks_flagged_prompt() {
    let fixture = fixtures::serve_panw(200, PANW_BLOCK).await;
    let params = format!(
        r#"{{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"panw-key","api_base":"{}","profile_name":"profile-1"}}"#,
        fixture.base
    );
    let (live, _base) = live("panw-block", &params).await;
    let mut data = Object::new();
    let result = live
        .apply_guardrail(
            sample_inputs(),
            &mut data,
            GuardrailInputType::Request,
            None,
        )
        .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = result else {
        panic!("panw apply did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    let Some(GuardrailValue::Object(error)) = detail.get("error") else {
        panic!("panw error detail did not carry an error object");
    };
    assert_eq!(map_text(error, "code"), Some("panw_prisma_airs_blocked"));
    assert_eq!(map_text(error, "type"), Some("guardrail_violation"));
    assert_eq!(map_text(error, "guardrail"), Some("guard-panw-block"));
    assert_eq!(map_text(error, "category"), Some("injection"));
    assert_eq!(
        map_text(error, "message"),
        Some("Prompt blocked by PANW Prisma AI Security policy (Category: injection)")
    );
    assert_eq!(fixture.recorded().len(), 1);
}

#[tokio::test]
async fn inspect_panw_apply_masks_blocked_prompt_when_enabled() {
    let fixture = fixtures::serve_panw(200, PANW_BLOCK_MASKED).await;
    let params = format!(
        r#"{{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"panw-key","api_base":"{}","profile_name":"profile-1","mask_on_block":true}}"#,
        fixture.base
    );
    let (live, _base) = live("panw-mask", &params).await;
    let mut data = Object::new();
    let returned = live
        .apply_guardrail(
            sample_inputs(),
            &mut data,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(returned.texts, Some(vec!["MASKED".to_owned()]));
    assert_eq!(fixture.recorded().len(), 1);
}

#[tokio::test]
async fn inspect_panw_pre_call_allows_clean_prompt_and_blocks_flagged() {
    let allow_fixture = fixtures::serve_panw(200, PANW_ALLOW).await;
    let allow_params = format!(
        r#"{{"guardrail":"panw_prisma_airs","mode":"pre_call","default_on":true,"api_key":"panw-key","api_base":"{}","profile_name":"profile-1"}}"#,
        allow_fixture.base
    );
    let (live, _base) = live("panw-pre-allow", &allow_params).await;
    let mut data = object(CHAT_DATA);
    let before = data.clone();
    let outcome = live
        .pre_call(&key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let PreCallOutcome::Data(returned) = outcome else {
        panic!("panw pre_call did not return the request data");
    };
    assert_eq!(returned.get("messages"), before.get("messages"));
    assert!(allow_fixture.recorded()[0].body.contains("hello"));

    let block_fixture = fixtures::serve_panw(200, PANW_BLOCK).await;
    let block_params = format!(
        r#"{{"guardrail":"panw_prisma_airs","mode":"pre_call","default_on":true,"api_key":"panw-key","api_base":"{}","profile_name":"profile-1"}}"#,
        block_fixture.base
    );
    let (blocking, _base) = live("panw-pre-block", &block_params).await;
    let mut blocked = object(CHAT_DATA);
    let result = blocking
        .pre_call(&key("{}"), &mut blocked, "completion")
        .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = result else {
        panic!("panw pre_call did not return an HTTP object failure");
    };
    assert_eq!(status, 400);
    let Some(GuardrailValue::Object(error)) = detail.get("error") else {
        panic!("panw pre_call detail did not carry an error object");
    };
    assert_eq!(map_text(error, "code"), Some("panw_prisma_airs_blocked"));
}

async fn assert_default_logging_hook(id: &str, params: &str) {
    let (live, _base) = live(id, params).await;
    let mut kwargs = object(CHAT_DATA);
    let mut result = value(CHAT_RESULT);
    let kwargs_before = kwargs.clone();
    let result_before = result.clone();
    live.logging_hook(&mut kwargs, &mut result, "completion")
        .await
        .unwrap();
    assert_eq!(kwargs, kwargs_before);
    assert_eq!(result, result_before);
}

#[tokio::test]
async fn inspect_vendors_without_logging_hook_use_the_default() {
    assert_default_logging_hook(
        "cisco-default",
        r#"{"guardrail":"cisco_ai_defense","mode":"pre_call","api_key":"cisco-key"}"#,
    )
    .await;
    assert_default_logging_hook(
        "panw-default",
        r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"panw-key"}"#,
    )
    .await;
    assert_default_logging_hook(
        "straiker-default",
        r#"{"guardrail":"straiker","mode":"pre_call","api_key":"sk_live_test"}"#,
    )
    .await;
}

async fn straiker_apply(
    fixture: &Fixture,
    id: &str,
    inputs: betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs,
) -> Result<betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs, GuardrailFailure> {
    let params = format!(
        r#"{{"guardrail":"straiker","mode":"pre_call","api_key":"sk_live_test","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _base) = live(id, &params).await;
    let mut data = object(r#"{"model":"gpt-4o"}"#);
    live.apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
}

#[tokio::test]
async fn inspect_straiker_blocks_and_allows() {
    let allow_fixture = fixtures::serve_straiker(200, r#"{"action":"NONE"}"#).await;
    let inputs = texts(&["scan me"]);
    let allowed = straiker_apply(&allow_fixture, "straiker-allow", inputs.clone()).await;
    assert_eq!(allowed.unwrap(), inputs);
    let seen = allow_fixture.recorded();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/api/v1/detect/webhook");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer sk_live_test")
    );
    assert!(seen[0].body.contains("scan me"));

    let block_fixture = fixtures::serve_straiker(
        200,
        r#"{"action":"BLOCKED","blocked_reason":"policy","blocked_by":["pii"],"turnId":"turn-1"}"#,
    )
    .await;
    let blocked = straiker_apply(&block_fixture, "straiker-block", texts(&["scan me"])).await;
    let Err(GuardrailFailure::GuardrailRaised {
        guardrail_name,
        message,
        wrap_default_message,
        status_code,
        blocked_content,
    }) = blocked
    else {
        panic!("straiker block did not raise a guardrail failure");
    };
    assert_eq!(guardrail_name.as_deref(), Some("guard-straiker-block"));
    assert_eq!(message, "policy");
    assert!(!wrap_default_message);
    assert_eq!(status_code, 400);
    assert!(blocked_content);
}

#[tokio::test]
async fn inspect_straiker_rewrites_intervened_prompt() {
    let fixture = fixtures::serve_straiker(
        200,
        r#"{"action":"GUARDRAIL_INTERVENED","texts":["rewritten"]}"#,
    )
    .await;
    let rewritten = straiker_apply(&fixture, "straiker-rewrite", texts(&["scan me"])).await;
    let returned = rewritten.unwrap();
    assert_eq!(returned.texts, Some(vec!["rewritten".to_owned()]));
}

fn cisco_blocked_stream(guardrail: &str) -> Vec<u8> {
    let mut line = format!(
        r#"data: {{"error":{{"error":"Blocked by Cisco AI Defense Guardrail","message":"Blocked by Cisco AI Defense Guardrail","provider":"cisco_ai_defense","guardrail":"{guardrail}","surface":"chat","direction":"output","action":"block","classifications":[],"severity":null,"rules":[],"explanation":null,"event_id":null,"code":400}}}}"#
    );
    line.push_str("\n\n");
    line.into_bytes()
}
