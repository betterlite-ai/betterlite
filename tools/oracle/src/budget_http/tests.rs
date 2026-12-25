#![cfg(test)]

use serde::Deserialize;

use self::peers::BudgetPeers;
use crate::case::{Compare, Request};
use crate::compare::compare_responses;
use crate::http::Response;
use betterlite_oracle_runner::case::Ignore;

mod fallbacks;
mod models;
mod observe;
mod peers;
mod reservations;
mod resets;

const REQUESTS: &str = include_str!("../../fixtures/budget-lifecycle/requests.yaml");
const SERVED: &str = include_str!("../../fixtures/budget-lifecycle/served.yaml");
const CHAT_REDIS: &str = include_str!("../../fixtures/budget-lifecycle/chat-redis.yaml");

// 64 prompt and 32 completion tokens at the fixtures' dyadic tariffs, exact in binary floating point
const COST: &str = "0.001953125";
// the counter of the seeded key sk-b071-budget-key, named after the sha256 of that key
const KEY_COUNTER: &str =
    "spend:key:2aa36ed100886302d6062c258dda1aa9218996d306e0e125e5a4051a9e9a9236";
const KEY_SPEND: &str =
    "SELECT spend::text FROM \"LiteLLM_VerificationToken\" WHERE user_id = 'budget-owner'";

const ERROR_TEXT: [(&str, &str); 1] = [("/error/message", "betterlite writes its own message")];
const KEY_CLOCKS: [(&str, &str); 3] = [
    (
        "/info/created_at",
        "each peer's database stamps its own row",
    ),
    (
        "/info/updated_at",
        "each peer's database stamps its own row",
    ),
    ("/info/last_active", "each peer stamps its own call time"),
];

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Requests {
    chat: Request,
    free_chat: Request,
    session_one: Request,
    session_two: Request,
    key_info: Request,
}

// both peers answer one request, and a difference fails with both bodies and both gateway logs
fn compared(peers: &BudgetPeers, request: &Request, ignore: &[(&str, &str)]) -> [Response; 2] {
    let answers = peers.send(request);
    let rules = Compare {
        headers: vec!["content-type".to_owned()],
        headers_present: Vec::new(),
        upstream_headers: Vec::new(),
        ignore: ignore
            .iter()
            .map(|(pointer, why)| Ignore {
                pointer: (*pointer).to_owned(),
                why: (*why).to_owned(),
            })
            .collect(),
        contracts: None,
    };
    let [litellm, betterlite] = &answers;
    if let Err(found) = compare_responses(litellm, betterlite, &rules) {
        panic!(
            "{} {}: {} at {}\nlitellm {} {}\nbetterlite {} {}\n{}",
            request.method,
            request.path,
            found.message,
            found.pointer,
            litellm.status,
            litellm.body,
            betterlite.status,
            betterlite.body,
            peers.transcripts()
        );
    }
    answers
}
