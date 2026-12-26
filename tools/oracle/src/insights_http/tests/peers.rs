use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::slice;
use std::str;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use betterlite_oracle_runner::case::BodyKind;
use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::{TempDir, tempdir};
use tokio::runtime::{Builder, Runtime};
use tokio::time;

use crate::case::{Compare, Request};
use crate::compare::compare_responses;
use crate::http::{Response, client, send};
use crate::insights_http::origin::{COUNT_PATH, Endpoint, MESSAGES_PATH, Reply};
use crate::insights_http::pair::{GATEWAY_BINARY, PeerInput, ProxyPair};
use crate::insights_http::transport::AnthropicFixture;

const CONFIG: &str = include_str!("../../../fixtures/native-cache-insights/config.yaml");
const SCRIPT: &str = include_str!("../../../fixtures/native-cache-insights/script.yaml");
const PREDICT_PATH: &str = "/cost/predict-cache";
const SETTLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);
const TTL: Duration = Duration::from_secs(300);
// a process may stamp its times at millisecond precision, so each bound gets that much room
const SLACK: Duration = Duration::from_millis(1);

pub(super) const CURRENT: &str = "b9280-current";
pub(super) const CANDIDATE: &str = "b9280-candidate";
pub(super) const TWIN: &str = "b9280-twin";
pub(super) const CURRENT_KEY: &str = "sk-ant-b9280-current";
pub(super) const CANDIDATE_KEY: &str = "sk-ant-b9280-candidate";
// a normal count transcript: the whole body, then the marked prefix
pub(super) const TOTAL: u32 = 5000;
pub(super) const PREFIX: u32 = 4096;
// the current arm's counts, then the candidate's, for one comparison of two deployment ids
pub(super) const TWO_ARMS: [u32; 4] = [TOTAL, PREFIX, TOTAL, PREFIX];
// index 0 is the LiteLLM peer and 1 the betterlite peer, the order of every pair below
pub(super) const BOTH: [usize; 2] = [0, 1];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Script {
    pub(super) prompt: Value,
    pub(super) compare: Compare,
    pub(super) written: Value,
    pub(super) read: Value,
    pub(super) stream: String,
    pub(super) failure: Value,
}

// one request a peer's fixture recorded, with the headers it reached Anthropic with
pub(super) struct Call {
    pub(super) endpoint: Endpoint,
    pub(super) headers: HeaderMap,
    pub(super) body: Value,
    pub(super) answered: bool,
}

#[derive(Serialize)]
struct CountReply {
    input_tokens: u32,
}

#[derive(Serialize)]
struct PredictBody<'body> {
    current_deployment_id: &'body str,
    candidate_deployment_id: &'body str,
    request: &'body Value,
}

// the wall clock around one peer's Messages call
pub(super) struct Window {
    pub(super) start: SystemTime,
    pub(super) end: SystemTime,
}

// fields drop in this order, so both gateways stop before the fixtures and the runtime that serves them
pub(super) struct CachePeers {
    pub(super) script: Script,
    pair: ProxyPair,
    // the LiteLLM and betterlite addresses, indexed like BOTH
    base_urls: [String; 2],
    fixtures: [AnthropicFixture; 2],
    pub(super) runtime: Runtime,
    client: Client,
    _config: TempDir,
}

pub(super) fn json_replies(status: StatusCode, bodies: &[Value]) -> Vec<Reply> {
    bodies
        .iter()
        .map(|body| Reply {
            status,
            content_type: "application/json",
            body: Bytes::from(body.to_string()),
            delay: Duration::ZERO,
        })
        .collect()
}

pub(super) fn counts(tokens: &[u32]) -> Vec<Reply> {
    let bodies: Vec<Value> = tokens
        .iter()
        .copied()
        .map(|input_tokens| serde_json::to_value(CountReply { input_tokens }).unwrap())
        .collect();
    json_replies(StatusCode::OK, &bodies)
}

// observed_at falls between the request start and the poll that saw the evidence, and expires_at is the request start plus the 5-minute TTL
pub(super) fn assert_evidence(evidence: &Value, window: &Window, settled: SystemTime) {
    let observed = evidence["observed_at"].as_f64().unwrap();
    let expires = evidence["expires_at"].as_f64().unwrap();
    let earliest = window.start.checked_sub(SLACK).unwrap();
    let latest = window.end.checked_add(SLACK).unwrap();
    let bounds = [
        earliest,
        settled,
        earliest.checked_add(TTL).unwrap(),
        latest.checked_add(TTL).unwrap(),
    ];
    let [first, seen, first_expiry, last_expiry] =
        bounds.map(|time| time.duration_since(UNIX_EPOCH).unwrap().as_secs_f64());
    assert!(first <= observed && observed <= seen, "{evidence}");
    assert!(
        first_expiry <= expires && expires <= last_expiry,
        "{evidence}"
    );
}

fn request(path: &str, body: Value) -> Request {
    Request {
        method: "POST".to_owned(),
        path: path.to_owned(),
        headers: [
            ("authorization", "Bearer oracle-master"),
            ("content-type", "application/json"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect(),
        body,
        body_kind: BodyKind::Json,
    }
}

impl CachePeers {
    // edited test shards run the oracle without building the gateway, so a live pair test looks for it first
    pub(super) fn start() -> Option<Self> {
        if !Path::new(GATEWAY_BINARY).exists() {
            return None;
        }
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // each peer reaches its own fixture, so every recorded call belongs to one process
        let fixtures = BOTH.map(|_| runtime.block_on(AnthropicFixture::start()).unwrap());
        let [litellm_env, betterlite_env] =
            [&fixtures[0], &fixtures[1]].map(|fixture| fixture.environment().unwrap());
        let config = tempdir().unwrap();
        let path = config.path().join("config.yaml");
        fs::write(&path, CONFIG).unwrap();
        let pair = ProxyPair::start(
            &PeerInput {
                config_path: &path,
                env: &litellm_env,
            },
            &PeerInput {
                config_path: &path,
                env: &betterlite_env,
            },
        )
        .unwrap();
        let base_urls = [&pair.litellm, &pair.betterlite].map(|gateway| gateway.base_url.clone());
        Some(Self {
            script: serde_saphyr::from_str(SCRIPT).unwrap(),
            pair,
            base_urls,
            fixtures,
            runtime,
            client: client().unwrap(),
            _config: config,
        })
    }

    pub(super) fn predict(&self, current: &str, candidate: &str) -> Request {
        request(
            PREDICT_PATH,
            serde_json::to_value(PredictBody {
                current_deployment_id: current,
                candidate_deployment_id: candidate,
                request: &self.script.prompt,
            })
            .unwrap(),
        )
    }

    pub(super) fn message(&self, model: &str, stream: bool) -> Request {
        let mut body = self.script.prompt.clone();
        body["model"] = Value::from(model);
        body["stream"] = Value::from(stream);
        request(MESSAGES_PATH, body)
    }

    pub(super) fn queue(&self, peers: &[usize], endpoint: Endpoint, replies: &[Reply]) {
        for peer in peers {
            let mut state = self.fixtures[*peer].exchanges.lock().unwrap();
            let queued = match endpoint {
                Endpoint::Messages => &mut state.messages,
                Endpoint::CountTokens => &mut state.counts,
            };
            queued.extend(replies.iter().cloned());
        }
    }

    pub(super) fn calls(&self, peer: usize) -> Vec<Call> {
        let state = self.fixtures[peer].exchanges.lock().unwrap();
        state
            .recorded
            .iter()
            .map(|recorded| Call {
                endpoint: recorded.endpoint,
                headers: recorded.headers.clone(),
                body: serde_json::from_slice(&recorded.body).unwrap(),
                answered: recorded.answered,
            })
            .collect()
    }

    // every request each fixture recorded, so a failure shows what both processes sent upstream
    pub(super) fn captures(&self) -> String {
        let mut text = String::new();
        for (peer, label) in BOTH.into_iter().zip(["litellm", "betterlite"]) {
            let state = self.fixtures[peer].exchanges.lock().unwrap();
            for recorded in &state.recorded {
                let path = match recorded.endpoint {
                    Endpoint::Messages => MESSAGES_PATH,
                    Endpoint::CountTokens => COUNT_PATH,
                };
                let body = str::from_utf8(&recorded.body).unwrap();
                writeln!(text, "{label} {path}: {body}").unwrap();
            }
        }
        text
    }

    // both peers answer one request, and a difference fails with both answers and both upstream captures
    pub(super) fn compared(&self, request: &Request) -> [Response; 2] {
        let answers = BOTH.map(|peer| send(&self.client, &self.base_urls[peer], request).unwrap());
        let [litellm, betterlite] = &answers;
        if let Err(found) = compare_responses(litellm, betterlite, &self.script.compare) {
            panic!(
                "{}: {} at {}\nlitellm {} {}\nbetterlite {} {}\n{}",
                request.path,
                found.message,
                found.pointer,
                litellm.status,
                litellm.body,
                betterlite.status,
                betterlite.body,
                self.captures()
            );
        }
        answers
    }

    // each peer's Messages call answered by the scripted reply, with the clock read around it
    pub(super) fn observe(&self, request: &Request, replies: &[Reply]) -> [Window; 2] {
        BOTH.map(|peer| {
            self.queue(&[peer], Endpoint::Messages, replies);
            let start = SystemTime::now();
            let answer = send(&self.client, &self.base_urls[peer], request).unwrap();
            let end = SystemTime::now();
            assert_eq!(answer.status, 200, "peer {peer}: {}", answer.body);
            Window { start, end }
        })
    }

    // the deployment's own buffered Messages call writes the prefix, and each peer is asked until that write is visible
    pub(super) fn warm(&self, model: &str, deployment: &str) {
        let written = json_replies(StatusCode::OK, slice::from_ref(&self.script.written));
        self.observe(&self.message(model, false), &written);
        for peer in BOTH {
            self.settle(peer, deployment);
        }
    }

    // the success callback runs after the reply, so the peer is asked again until the deployment's own arm is warm
    pub(super) fn settle(&self, peer: usize, deployment: &str) -> SystemTime {
        let poll = self.predict(deployment, deployment);
        let deadline = Instant::now().checked_add(SETTLE).unwrap();
        loop {
            self.queue(&[peer], Endpoint::CountTokens, &counts(&[TOTAL, PREFIX]));
            let answer = send(&self.client, &self.base_urls[peer], &poll).unwrap();
            if answer.body["stay"]["cache_state"] == "warm" {
                return SystemTime::now();
            }
            assert!(
                Instant::now() < deadline,
                "peer {peer} never saw {deployment} warm, last answer {} {}\n{}",
                answer.status,
                answer.body,
                self.captures()
            );
            self.runtime.block_on(async { time::sleep(POLL).await });
        }
    }

    pub(super) fn close(self) {
        let Self {
            pair,
            fixtures,
            runtime,
            ..
        } = self;
        drop(pair);
        for fixture in fixtures {
            runtime.block_on(fixture.stop()).unwrap();
        }
    }
}
