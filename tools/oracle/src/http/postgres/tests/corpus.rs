#![cfg(test)]

use std::fs;
use std::path::Path;

use futures_util::stream::{self, StreamExt as _};

use crate::OracleError;
use crate::case::HttpCase;
use crate::case::decode_case;
use betterlite_postgres_fixture::error::FixtureError;

use super::Counted;
use super::pinned_schema;
use super::replay_genai_seed;

const SEARCH_LOOP: &str = "interception-chat-provider-openai-search-loop.yaml";
const SEARCH_TWICE: &str = "interception-chat-provider-openai-search-twice.yaml";
const FORCED_CHOICE: &str = "interception-chat-provider-openai-forced-choice.yaml";
const ONE_SEARCH: &[&str] = &["tool_calls", "results", "stop"];
const TWO_SEARCHES: &[&str] = &["tool_calls", "results", "tool_calls", "results", "stop"];

#[tokio::test]
async fn replays_the_http_case_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/http_case");
    // a seed folder under http_case belongs to the fixture extension that replays it
    let mut paths = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect::<Vec<_>>();
    paths.sort();
    stream::iter(paths)
        .for_each(|path| async move {
            let bytes = fs::read(path.as_path()).unwrap();
            let result = decode_case(Path::new("<bytes>"), &bytes);
            let name = path.file_name().and_then(|value| value.to_str()).unwrap();
            replay_seed(name, result).await;
        })
        .await;
}

// the seed's file name names the fixture extension that replays it, and an unknown name must not decode
async fn replay_seed(name: &str, result: Result<HttpCase, OracleError>) {
    match name {
        "postgres-valid.yaml" | "postgres-key-states.yaml" => assert!(result.is_ok()),
        "postgres-unknown-field.yaml"
        | "postgres-malformed.yaml"
        | "postgres-truncated-rows.yaml" => {
            assert!(matches!(result, Err(OracleError::CaseParse { .. })));
        }
        "postgres-duplicate-identity.yaml" => assert!(matches!(
            result,
            Err(OracleError::HttpCaseFixture {
                source: FixtureError::DuplicateIdentity { .. }
            })
        )),
        "postgres-missing-principal.yaml" => assert!(matches!(
            result,
            Err(OracleError::HttpCaseFixture {
                source: FixtureError::MissingReference { .. }
            })
        )),
        "genai-generate-content.yaml"
        | "genai-generate-content-body-model.yaml"
        | "genai-generate-content-provider-error.yaml"
        | "genai-stream-generate-content.yaml"
        | "genai-count-tokens-unauthenticated.yaml"
        | "genai-count-tokens.yaml" => replay_genai_seed(result, Counted::Original).await,
        "genai-count-tokens-total.yaml" => replay_genai_seed(result, Counted::Total(41)).await,
        "genai-count-tokens-no-reply.yaml" => replay_genai_seed(result, Counted::None).await,
        "coordination-redis-settings-save.yaml" => assert_redis_seed(result),
        "vault-config-probe.yaml" => assert_vault_seed(result.unwrap()),
        "user-banner-corrupt-row.yaml" => assert_banner_seed(result.unwrap()),
        "postgres-budget-soft-budget.yaml" => pinned_schema::replay_budget_seed(result),
        SEARCH_LOOP => assert_chat_seed(result.unwrap(), ONE_SEARCH, false),
        SEARCH_TWICE => assert_chat_seed(result.unwrap(), TWO_SEARCHES, false),
        FORCED_CHOICE => assert_chat_seed(result.unwrap(), ONE_SEARCH, true),
        "mcp-auth-parity-session-bearer-forged.yaml" => assert_mcp_auth_seed(result.unwrap()),
        _ if name.starts_with("mcp-gateway-parity-") || name.starts_with("mcp-llm-tools-") => {
            assert!(result.is_ok(), "{name} should decode");
        }
        _ => assert!(result.is_err(), "{name} should be rejected"),
    }
}

fn assert_chat_seed(case: HttpCase, expected: &[&str], forced: bool) {
    let steps = case.steps.unwrap();
    assert_eq!(steps.len(), 1);
    let request = &steps[0].request;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    assert_eq!(
        request.body.pointer("/tools/0/type").unwrap(),
        "web_search_20250305"
    );
    if forced {
        assert_eq!(
            request.body.pointer("/tool_choice/function/name").unwrap(),
            "litellm_web_search"
        );
    } else {
        assert!(request.body.get("tool_choice").is_none());
    }
    let replies: Vec<_> = case
        .upstream
        .iter()
        .map(|reply| {
            assert_eq!(reply.status, 200);
            let body = reply.body.as_ref().unwrap();
            if body.get("results").is_some() {
                "results"
            } else {
                body.pointer("/choices/0/finish_reason")
                    .unwrap()
                    .as_str()
                    .unwrap()
            }
        })
        .collect();
    assert_eq!(replies, expected);
}

fn assert_redis_seed(result: Result<HttpCase, OracleError>) {
    let case = result.expect("the coordination Redis seed decodes");
    assert_eq!(case.request.method, "POST");
    assert_eq!(case.request.path, "/coordination_redis/settings");
}

fn assert_vault_seed(case: HttpCase) {
    let steps = case.steps.unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].request.method, "POST");
    assert_eq!(steps[0].request.path, "/config_overrides/hashicorp_vault");
    assert_eq!(steps[1].request.method, "POST");
    assert_eq!(
        steps[1].request.path,
        "/config_overrides/hashicorp_vault/test_connection"
    );
}

fn assert_mcp_auth_seed(case: HttpCase) {
    assert_eq!(case.upstream.len(), 1);
    let steps = case.steps.unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0].request.path, "/mcp/");
    assert_eq!(steps[0].compare.headers_present, ["www-authenticate"]);
    assert!(steps[2].compare.headers_present.is_empty());
    assert_eq!(
        steps[2].request.headers.get("x-litellm-api-key"),
        Some(&String::from("sk-not-a-key"))
    );
}

fn assert_banner_seed(case: HttpCase) {
    let seed = case.database.unwrap().seed;
    assert!(seed.ui_settings.contains_key("user_banner"));
    assert_eq!(case.steps.unwrap().len(), 2);
}
