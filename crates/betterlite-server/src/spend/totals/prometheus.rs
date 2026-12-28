use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Extension;
use axum::routing::{MethodRouter, get};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::prometheus_query::clock::{Clock, SystemClock};
use betterlite_logging::prometheus_query::daily_spend::{
    PrometheusDailySpend, daily_spend_from_prometheus,
};
use betterlite_logging::prometheus_query::error::QueryError;
use betterlite_logging::prometheus_query::http_transport::HttpPrometheusTransport;
use betterlite_logging::prometheus_query::transport::Transport;
use betterlite_logging::prometheus_query::{PrometheusQuery, PrometheusSettings};

use super::handlers::{Report, respond};
use super::state::TotalsState;

#[derive(Debug, thiserror::Error)]
pub enum DailySpendFailure<Failure> {
    #[error("the Prometheus daily spend query failed")]
    Query {
        #[source]
        source: QueryError<Failure>,
    },
}

#[async_trait]
pub trait DailySpendSource: Send + Sync {
    type Failure: Error + Send + Sync + 'static;

    async fn daily_spend(
        &self,
        api_key: Option<&str>,
    ) -> Result<Vec<PrometheusDailySpend>, Self::Failure>;
}

pub struct PrometheusDailySpendSource<Fetch, Time> {
    pub query: PrometheusQuery<Fetch, Time>,
}

pub type ProductionDailySpend = PrometheusDailySpendSource<HttpPrometheusTransport, SystemClock>;

pub(crate) fn logs_route(state: TotalsState<ProductionDailySpend>) -> MethodRouter {
    get(respond::<ProductionDailySpend>)
        .layer(Extension(Report::Logs))
        .with_state(state)
}

#[async_trait]
impl<Fetch, Time> DailySpendSource for PrometheusDailySpendSource<Fetch, Time>
where
    Fetch: Transport,
    Time: Clock,
{
    type Failure = DailySpendFailure<Fetch::Error>;

    async fn daily_spend(
        &self,
        api_key: Option<&str>,
    ) -> Result<Vec<PrometheusDailySpend>, Self::Failure> {
        daily_spend_from_prometheus(&self.query, api_key)
            .await
            .map_err(|source| DailySpendFailure::Query { source })
    }
}

#[must_use]
pub fn daily_spend_source(
    environment: &BTreeMap<String, String>,
    client: &ProxiedClient,
) -> Option<Arc<ProductionDailySpend>> {
    let settings = PrometheusSettings::from_lookup(environment);
    // LiteLLM's is_prometheus_connected is false while PROMETHEUS_URL is None, and the route then reads the database views
    settings.url.is_some().then(|| {
        Arc::new(PrometheusDailySpendSource {
            query: PrometheusQuery {
                settings,
                transport: HttpPrometheusTransport {
                    client: client.clone(),
                },
                clock: SystemClock,
            },
        })
    })
}
