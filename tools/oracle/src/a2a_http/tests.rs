#![cfg(test)]

use std::path::Path;

use betterlite_oracle_runner::case::read_case_files;
use betterlite_postgres_fixture::connection::RandomDatabaseName;
use chrono::DateTime;

use crate::case::{Case, decode_case};
use crate::cli::Options;
use crate::http::Response;
use crate::runner::{group_key, run_group_with_url};
use crate::tests::booted_pair::{capture, provider_requests};

// LiteLLM's own answer to each send case: two sides that fail the same way pass the comparison without sending anything
#[derive(Clone, Copy)]
enum Answer {
    Sent(&'static str),
    Converted(&'static str),
    Streamed(&'static str),
    Refused { code: i64, status: u16 },
}

// in file order, the order the oracle loads the folder and the mock plays its answers
const EXPECTED: [(&str, Answer); 11] = [
    ("a2a-sends-agentcore-jwt-send", Answer::Sent("It is sunny.")),
    (
        "a2a-sends-bridge-openai-send",
        Answer::Sent("Hello from the agent."),
    ),
    (
        "a2a-sends-bridge-openai-stream",
        Answer::Streamed("One, two."),
    ),
    (
        "a2a-sends-bridge-provider-bad-request",
        Answer::Refused {
            code: -32602,
            status: 400,
        },
    ),
    (
        "a2a-sends-langflow-send-session",
        Answer::Sent("Buenos dias."),
    ),
    (
        "a2a-sends-native-card-missing",
        Answer::Refused {
            code: -32603,
            status: 500,
        },
    ),
    (
        "a2a-sends-native-send-localhost-card",
        Answer::Sent("Paris."),
    ),
    (
        "a2a-sends-native-send-v1-caller",
        Answer::Converted("Seven."),
    ),
    (
        "a2a-sends-native-stream",
        Answer::Streamed("Autumn moonlight"),
    ),
    (
        "a2a-sends-pydantic-send-polling",
        Answer::Sent("Bring bread and fruit."),
    ),
    (
        "a2a-sends-watsonx-cp4d-send",
        Answer::Sent("The ticket asks for a refund."),
    ),
];

fn send_cases() -> Vec<Case> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("cases/agents/a2a-sends");
    read_case_files(&[folder])
        .unwrap()
        .iter()
        .map(|(path, text)| decode_case(path, text.as_bytes()).unwrap())
        .collect()
}

fn assert_bridge_history(case: &Case, response: &Response) {
    let task = &response.body[0]["result"];
    let entry = &task["history"][0];
    let input = &case.request.body["params"]["message"]["parts"];
    let parts = entry["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert!(input[0].get("metadata").is_none());
    assert_eq!(parts[0]["kind"], "text");
    assert_eq!(parts[0]["text"], "Count to two.");
    assert!(parts[0].get("metadata").unwrap().is_null());
    assert_eq!(parts[1]["metadata"]["language"], "en");
    assert_eq!(parts[1], input[1]);
    assert_eq!(entry["taskId"], task["id"]);
    assert_eq!(entry["contextId"], task["contextId"]);
    // The proxy stamps both updates at emission, so the two boots cannot compare their wall clocks.
    for index in [1_usize, 3] {
        let timestamp = response.body[index]["result"]["status"]["timestamp"]
            .as_str()
            .unwrap();
        let time = DateTime::parse_from_rfc3339(timestamp).unwrap();
        assert_eq!(time.offset().local_minus_utc(), 0);
    }
}

fn assert_stream(case: &Case, response: &Response, text: &str) {
    let name = &case.name;
    assert_eq!(response.status, 200, "{name}");
    assert!(response.headers["content-type"].starts_with("text/event-stream"));
    let events = response.body.as_array().unwrap();
    assert_eq!(events.len(), 4, "{name}");
    assert!(
        events
            .iter()
            .all(|event| event["result"].is_object() && event.get("error").is_none()),
        "{name}"
    );
    let task = &events[0]["result"];
    assert_eq!(task["kind"], "task", "{name}");
    assert_eq!(task["status"]["state"], "submitted", "{name}");
    if name == "a2a-sends-bridge-openai-stream" {
        assert_bridge_history(case, response);
    }
    assert!(
        events[1..].iter().all(|event| {
            event["result"]["taskId"] == task["id"]
                && event["result"]["contextId"] == task["contextId"]
        }),
        "{name}"
    );
    let working = &events[1]["result"];
    assert_eq!(working["kind"], "status-update", "{name}");
    assert_eq!(working["status"]["state"], "working", "{name}");
    assert_eq!(working["final"], false, "{name}");
    let update = &events[2]["result"];
    assert_eq!(update["kind"], "artifact-update", "{name}");
    assert_eq!(update["artifact"]["parts"][0]["text"], text, "{name}");
    let completed = &events[3]["result"];
    assert_eq!(completed["kind"], "status-update", "{name}");
    assert_eq!(completed["status"]["state"], "completed", "{name}");
    assert_eq!(completed["final"], true, "{name}");
}

fn assert_answer(case: &Case, response: &Response, answer: Answer) {
    let name = &case.name;
    match answer {
        Answer::Sent(text) | Answer::Converted(text) => {
            assert_eq!(response.status, 200, "{name}");
            assert!(response.headers["content-type"].starts_with("application/json"));
            assert!(response.body.get("error").is_none(), "{name}");
            let result = &response.body["result"];
            assert!(result.is_object(), "{name}");
            let message = if matches!(answer, Answer::Converted(_)) {
                &result["message"]
            } else {
                result
            };
            assert_eq!(message["parts"][0]["text"], text, "{name}");
        }
        Answer::Streamed(text) => assert_stream(case, response, text),
        Answer::Refused { code, status } => {
            assert_eq!(response.status, status, "{name}");
            assert_eq!(response.body["error"]["code"], code, "{name}");
            assert!(response.body.get("result").is_none(), "{name}");
        }
    }
}

fn assert_every_answer(root: &Path, cases: &[Case]) {
    for (case, (name, answer)) in cases.iter().zip(EXPECTED) {
        assert_answer(case, &capture(root, name, "litellm"), answer);
        let requests = provider_requests(root, name, "litellm");
        assert_eq!(requests.len(), case.upstream.len(), "{name}");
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
    assert_every_answer(root.path(), &cases);
}
