use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_provider::billing::{
    BillingHttpGet, BillingHttpRequest, BillingHttpResponse, BillingTransportError,
};
use http::header::AUTHORIZATION;
use rust_decimal::Decimal;
use serde::Serialize;

const DAY: usize = 86_400;
const MAX_SPAN: u64 = 15_552_000;

enum Mode {
    Success,
    ZeroBill,
    ProviderFailure,
    Invalid,
}

pub(super) struct RecordingBilling {
    mode: Mode,
    // Keep only the last validated query. Never retain the bearer header.
    pub(super) last_query: Mutex<Vec<(String, String)>>,
}

impl RecordingBilling {
    // Both gateways receive the selector installed by the capture billing fixture.
    pub(super) fn select(environment: &BTreeMap<String, String>) -> Option<Self> {
        let value = environment.get("CAPTURE_BILLING_FIXTURE")?;
        let mode = match value.as_str() {
            "success" => Mode::Success,
            "zero_bill" => Mode::ZeroBill,
            "provider_failure" => Mode::ProviderFailure,
            _ => Mode::Invalid,
        };
        Some(Self {
            mode,
            last_query: Mutex::default(),
        })
    }

    fn answer(&self, request: &BillingHttpRequest) -> Option<BillingHttpResponse> {
        if request.url != "https://api.openai.com/v1/organization/costs"
            || request.headers.get(AUTHORIZATION)? != "Bearer oracle-admin"
        {
            return None;
        }
        let (start, end) = window(&request.query)?;
        self.last_query
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&request.query);
        match self.mode {
            Mode::Success => Some(BillingHttpResponse {
                status: 200,
                body: day_buckets(start, end)?,
            }),
            Mode::ZeroBill => Some(BillingHttpResponse {
                status: 200,
                body: br#"{"data":[]}"#.to_vec(),
            }),
            Mode::ProviderFailure => Some(BillingHttpResponse {
                status: 500,
                body: b"billing unavailable".to_vec(),
            }),
            Mode::Invalid => None,
        }
    }
}

#[async_trait]
impl BillingHttpGet for RecordingBilling {
    async fn get_billing(
        &self,
        request: BillingHttpRequest,
    ) -> Result<BillingHttpResponse, BillingTransportError> {
        Ok(self
            .answer(&request)
            .unwrap_or_else(|| BillingHttpResponse {
                status: 599,
                body: b"unexpected capture billing request".to_vec(),
            }))
    }
}

fn window(query: &[(String, String)]) -> Option<(u64, u64)> {
    let fields: Vec<_> = query
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let [
        ("start_time", start),
        ("end_time", end),
        ("bucket_width", "1d"),
        ("limit", "180"),
        projects @ ..,
    ] = fields.as_slice()
    else {
        return None;
    };
    if !projects
        .iter()
        .all(|field| matches!(field, ("project_ids[]", "proj-alpha" | "proj-beta")))
    {
        return None;
    }
    let first = start.parse::<u64>().ok()?;
    let last = end.parse::<u64>().ok()?;
    let span = last.checked_sub(first)?;
    let seconds = u64::try_from(DAY).ok()?;
    if !(seconds..=MAX_SPAN).contains(&span) || !span.is_multiple_of(seconds) {
        return None;
    }
    Some((first, last))
}

fn day_buckets(start: u64, end: u64) -> Option<Vec<u8>> {
    let data = (start..end)
        .step_by(DAY)
        .map(|start_time| Bucket {
            start_time,
            results: [Cost {
                amount: Amount {
                    value: Decimal::from(if start_time == start { 10_u8 } else { 5_u8 }),
                    currency: "usd",
                },
            }],
        })
        .collect();
    serde_json::to_vec(&Page { data }).ok()
}

#[derive(Serialize)]
struct Page {
    data: Vec<Bucket>,
}

#[derive(Serialize)]
struct Bucket {
    start_time: u64,
    results: [Cost; 1],
}

#[derive(Serialize)]
struct Cost {
    amount: Amount,
}

#[derive(Serialize)]
struct Amount {
    #[serde(serialize_with = "rust_decimal::serde::arbitrary_precision::serialize")]
    value: Decimal,
    currency: &'static str,
}
