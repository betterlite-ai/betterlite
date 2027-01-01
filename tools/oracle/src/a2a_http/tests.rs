#![cfg(test)]

use std::path::Path;

use betterlite_oracle_runner::case::read_case_files;
use betterlite_postgres_fixture::connection::RandomDatabaseName;

use crate::case::{Case, decode_case};
use crate::cli::Options;
use crate::http::Response;
use crate::runner::{group_key, run_group_with_url};
use crate::tests::booted_pair::capture;

// LiteLLM's own answer to each send case: two sides that fail the same way pass the comparison without sending anything
#[derive(Clone, Copy)]
enum Answer {
    Sent,
    Streamed,
    Refused { code: i64, status: u16 },
}

// in file order, the order the oracle loads the folder and the mock plays its answers
const EXPECTED: [(&str, Answer); 11] = [
    ("a2a-sends-agentcore-jwt-send", Answer::Sent),
    ("a2a-sends-bridge-openai-send", Answer::Sent),
    ("a2a-sends-bridge-openai-stream", Answer::Streamed),
    (
        "a2a-sends-bridge-provider-bad-request",
        Answer::Refused {
            code: -32602,
            status: 400,
        },
    ),
    ("a2a-sends-langflow-send-session", Answer::Sent),
    (
        "a2a-sends-native-card-missing",
        Answer::Refused {
            code: -32603,
            status: 500,
        },
    ),
    ("a2a-sends-native-send-localhost-card", Answer::Sent),
    ("a2a-sends-native-send-v1-caller", Answer::Sent),
    ("a2a-sends-native-stream", Answer::Streamed),
    ("a2a-sends-pydantic-send-polling", Answer::Sent),
    ("a2a-sends-watsonx-cp4d-send", Answer::Sent),
];

fn send_cases() -> Vec<Case> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("cases/agents/a2a-sends");
    read_case_files(&[folder])
        .unwrap()
        .iter()
        .map(|(path, text)| decode_case(path, text.as_bytes()).unwrap())
        .collect()
}

fn assert_answer(name: &str, response: &Response, answer: Answer) {
    match answer {
        Answer::Sent => {
            assert_eq!(response.status, 200, "{name}");
            assert!(response.headers["content-type"].starts_with("application/json"));
            assert!(response.body["result"].is_object(), "{name}");
            assert!(response.body.get("error").is_none(), "{name}");
        }
        Answer::Streamed => {
            assert_eq!(response.status, 200, "{name}");
            assert!(response.headers["content-type"].starts_with("text/event-stream"));
            let events = response.body.as_array().unwrap();
            assert!(!events.is_empty(), "{name}");
            assert!(
                events
                    .iter()
                    .all(|event| event["result"].is_object() && event.get("error").is_none()),
                "{name}"
            );
        }
        Answer::Refused { code, status } => {
            assert_eq!(response.status, status, "{name}");
            assert_eq!(response.body["error"]["code"], code, "{name}");
            assert!(response.body.get("result").is_none(), "{name}");
        }
    }
}

fn assert_every_answer(root: &Path) {
    for (name, answer) in EXPECTED {
        assert_answer(name, &capture(root, name, "litellm"), answer);
    }
}

#[test]
fn litellm_answers_every_send_case() {
    let cases = send_cases();
    let names: Vec<_> = cases.iter().map(|case| case.name.as_str()).collect();
    let expected: Vec<_> = EXPECTED.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, expected);
    // one gateway pair boots from the first case, so every case must carry the same config, env and files
    let keys: Vec<_> = cases.iter().map(group_key).collect();
    assert_eq!(keys, vec![group_key(&cases[0]); cases.len()]);
    let root = tempfile::tempdir().unwrap();
    let options = Options {
        self_check: true,
        paths: Vec::new(),
    };
    let outcomes =
        run_group_with_url(&options, root.path(), &cases, None, &mut RandomDatabaseName).unwrap();
    assert_eq!(outcomes, vec![false; cases.len()]);
    assert_every_answer(root.path());
}
