use std::io;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_core::api::response_synthetic_events::billing::UsageEstimate;
use betterlite_core::api::response_synthetic_events::stamping::{
    CostTarget, ResponsesCostCalculator,
};
use betterlite_openai::api::responses_objects::ResponseApiUsage;
use betterlite_oracle_helper_api::error::HelperError;
use rust_decimal::Decimal;

use super::support::{CostSpec, value_error};

pub(super) struct CostProbe {
    answer: Option<Decimal>,
    raises: bool,
    pub(super) calls: AtomicUsize,
}

impl CostProbe {
    pub(super) fn new(spec: Option<&CostSpec>) -> Result<Option<Self>, Box<HelperError>> {
        let Some(given) = spec else {
            return Ok(None);
        };
        let (answer, raises) = match given {
            CostSpec::Value { cost } => (
                Some(Decimal::from_str(cost).map_err(|error| value_error(error.to_string()))?),
                false,
            ),
            CostSpec::Null => (None, false),
            CostSpec::Raise => (None, true),
        };
        Ok(Some(Self {
            answer,
            raises,
            calls: AtomicUsize::new(0),
        }))
    }
}

#[async_trait]
impl ResponsesCostCalculator for CostProbe {
    type Error = io::Error;

    async fn response_cost(
        &self,
        _target: &CostTarget<'_>,
    ) -> Result<Option<Decimal>, Self::Error> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.raises {
            return Err(io::Error::other("cost lookup failed"));
        }
        Ok(self.answer)
    }
}

pub(super) struct FixedEstimate {
    pub(super) answer: Option<ResponseApiUsage>,
    pub(super) calls: AtomicUsize,
}

#[async_trait]
impl UsageEstimate for FixedEstimate {
    async fn estimate(&self) -> Option<ResponseApiUsage> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.answer.clone()
    }
}
