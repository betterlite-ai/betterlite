use crate::websocket_driver::compare_transcript;
use crate::websocket_driver::provider::ProviderObservation;
use crate::websocket_driver::service::{Arguments, ServiceTag};
use betterlite_models::decisions::Json;
use betterlite_oracle_runner::case::UpstreamAnswer;
use betterlite_oracle_runner::compare::helper::HelperOutput;
use betterlite_postgres_fixture::seed::DatabaseFixture;
use serde::{Deserialize, Serialize};
use serde_with::{As, FromInto, Same};
use std::collections::BTreeMap;

use fixture::FixtureFrame;

pub const MAX_FRAMES: usize = 1024;
pub const MAX_FRAME_BYTES: usize = 0x0010_0000;
pub const MAX_CAPTURE_BYTES: usize = 0x0100_0000;
pub const MAX_EXECUTION_SECONDS: u64 = 120;

#[derive(Debug, Clone, Copy)]
pub struct OracleLimits {
    pub max_frames: usize,
    pub max_frame_bytes: usize,
    pub max_capture_bytes: usize,
    pub max_execution_seconds: u64,
}

impl Default for OracleLimits {
    fn default() -> Self {
        Self {
            max_frames: MAX_FRAMES,
            max_frame_bytes: MAX_FRAME_BYTES,
            max_capture_bytes: MAX_CAPTURE_BYTES,
            max_execution_seconds: MAX_EXECUTION_SECONDS,
        }
    }
}

// Resolved by B1011/B528; B901 reads neither environment variable itself.
#[derive(Debug, Clone, Copy)]
pub struct RealtimeSettings {
    pub credential_timeout_seconds: f64,
    pub max_message_size_bytes: Option<usize>,
}

impl Default for RealtimeSettings {
    fn default() -> Self {
        Self {
            credential_timeout_seconds: 20.0,
            max_message_size_bytes: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WebSocketBounds {
    pub limits: OracleLimits,
    pub settings: RealtimeSettings,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketCase {
    pub kind: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub config: String,
    pub database: Option<Box<DatabaseFixture>>,
    pub max_parallel_requests: Option<i32>,
    #[serde(default)]
    pub http: Vec<UpstreamAnswer>,
    #[serde(default)]
    pub no_upstream: bool,
    #[serde(default)]
    pub additional_paths: Vec<String>,
    pub followup_path: Option<String>,
    pub expected_upstream_query: Option<String>,
    pub service: Option<ServiceTag>,
    #[serde(default)]
    pub driver: Driver,
    #[serde(
        default,
        deserialize_with = "As::<FromInto<Arguments<FixtureFrame>>>::deserialize"
    )]
    pub input: Arguments,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub requested_subprotocols: Vec<String>,
    pub expected_http_status: u16,
    #[serde(with = "As::<Option<Same>>")]
    pub negotiated_subprotocol: Option<String>,
    #[serde(deserialize_with = "As::<Vec<FromInto<FixtureFrame>>>::deserialize")]
    pub frames: Vec<Frame>,
    pub close: Option<Close>,
    #[serde(default = "default_execution_seconds")]
    pub execution_seconds: u64,
    pub upstream_status: Option<u16>,
    pub expected_upstream_auth: Option<String>,
    pub expected_refusal_body: Option<String>,
    pub expected_error: Option<ExpectedError>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExpectedError {
    pub class: String,
    pub message: String,
}

fn first_mismatch(checks: &[(bool, &str)]) -> Result<(), String> {
    for &(equal, pointer) in checks {
        if !equal {
            return Err(pointer.to_owned());
        }
    }
    Ok(())
}

pub(crate) fn upstream_matches(
    case: &WebSocketCase,
    record: &ProviderObservation,
) -> Result<(), String> {
    let uri = &record.request_uri;
    let query = uri.split_once('?').map_or("", |(_, query)| query);
    let expected = case.expected_upstream_query.as_deref().unwrap_or_default();
    let authorized = record.authorization == case.expected_upstream_auth;
    first_mismatch(&[
        (record.connection_count == 1, "/upstream/connection_count"),
        (query == expected, "/upstream/query"),
        (authorized, "/upstream/authorization"),
    ])?;
    if case.upstream_status.is_none() {
        direction_matches(&case.frames, &record.frames)?;
        close_matches(case.close.as_ref(), record.close.as_ref())?;
    }
    Ok(())
}

pub(crate) fn output_matches(case: &WebSocketCase, output: &HelperOutput) -> Result<(), String> {
    match (&output.value, &output.error, &case.expected_error) {
        (Some(value), None, None) => compare_transcript(
            case,
            &serde_json::from_value(value.clone()).map_err(|error| format!("/value: {error}"))?,
        ),
        (None, Some(error), Some(expected)) => first_mismatch(&[
            (error.class == expected.class, "/error/class"),
            (error.message == expected.message, "/error/message"),
        ]),
        _ => Err("/ok".to_owned()),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub direction: Direction,
    pub action: Action,
    pub text: Option<String>,
    pub binary: Option<String>,
    pub binary_data: Option<Vec<u8>>,
    pub barrier: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    ClientToProvider,
    ProviderToClient,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Send,
    Expect,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Close {
    pub initiator: Initiator,
    pub code: u16,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Initiator {
    Client,
    Provider,
}

impl Initiator {
    #[must_use]
    pub const fn for_direction(sending: Direction) -> Self {
        match sending {
            Direction::ClientToProvider => Self::Client,
            Direction::ProviderToClient => Self::Provider,
        }
    }
}

pub fn direction_matches(expected: &[Frame], observed: &[Frame]) -> Result<(), String> {
    for direction in [Direction::ClientToProvider, Direction::ProviderToClient] {
        let peer = |frame: &&Frame| frame.direction == direction;
        compare_frames(expected.iter().filter(peer), observed.iter().filter(peer))?;
    }
    Ok(())
}

fn compare_frames<'frame, Frames>(wanted: Frames, seen: Frames) -> Result<(), String>
where
    Frames: Iterator<Item = &'frame Frame>,
{
    let mut actual = seen.enumerate();
    for (index, left) in wanted.enumerate() {
        let mismatch = || changed_peer_path(index, left);
        let (_, right) = actual.next().ok_or_else(mismatch)?;
        if left.action != right.action {
            let peer = peer_name(left.direction);
            return Err(format!("/{peer}/frames/{index}/action"));
        }
        if left.binary_data != right.binary_data || !same_text(left, right) {
            return Err(mismatch());
        }
    }
    if let Some((index, extra)) = actual.next() {
        return Err(changed_peer_path(index, extra));
    }
    Ok(())
}

fn same_text(left: &Frame, right: &Frame) -> bool {
    let decode = |frame: &Frame| serde_json::from_str::<Json>(frame.text.as_deref()?).ok();
    left.text == right.text
        || decode(left)
            .zip(decode(right))
            .is_some_and(|(expected, observed)| event_matches(&expected, &observed))
}

// A fixture may mark a generated session, event, or item id. Every other key and array position must match.
fn event_matches(expected: &Json, observed: &Json) -> bool {
    match (expected, observed) {
        (Json::Text(mark), Json::Text(id)) if mark == "$generated" => !id.is_empty(),
        (Json::Object(fields), Json::Object(values)) => {
            fields.len() == values.len()
                && fields.iter().all(|(field, value)| {
                    let item = values.get(field);
                    item.is_some_and(|found| event_matches(value, found))
                })
        }
        (Json::List(items), Json::List(actual)) => {
            let mut pairs = items.iter().zip(actual);
            items.len() == actual.len() && pairs.all(|(want, got)| event_matches(want, got))
        }
        _ => expected == observed,
    }
}

fn changed_peer_path(index: usize, frame: &Frame) -> String {
    let payload = frame.text.as_ref().map_or("binary", |_| "text");
    format!("/{}/frames/{index}/{payload}", peer_name(frame.direction))
}

const fn peer_name(direction: Direction) -> &'static str {
    match direction {
        Direction::ClientToProvider => "client",
        Direction::ProviderToClient => "provider",
    }
}

pub fn close_matches(expected: Option<&Close>, observed: Option<&Close>) -> Result<(), String> {
    match (expected, observed) {
        (None, None) => Ok(()),
        (Some(wanted), Some(actual)) => first_mismatch(&[
            (wanted.initiator == actual.initiator, "/close/initiator"),
            (wanted.code == actual.code, "/close/code"),
            (wanted.reason == actual.reason, "/close/reason"),
        ]),
        (None, Some(_)) | (Some(_), None) => Err("/close".to_owned()),
    }
}

pub mod decode;
mod fixture;
mod tests;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    #[default]
    Gateway,
    Service,
}

const fn default_execution_seconds() -> u64 {
    MAX_EXECUTION_SECONDS
}
