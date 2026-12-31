use std::future::{Ready, ready};
use std::time::SystemTime;

use rand::Rng;

use crate::cost_routing::keys::minute_label;
use crate::latency_observations::samples::ModelGroupSamples;
use crate::latency_observations::{LatencyObservations, minute_key};
use crate::latency_routing::service::{LatencyRouting, RoutingArgs, Selection};
use crate::router_core::error::RoutingError;
use crate::strategy::StrategyContext;
use crate::strategy_dispatch::args::{LatencyArgs, SelectorArgs};

mod tests;

pub(super) fn select<R>(
    context: &StrategyContext<'_>,
    random: &mut R,
) -> Ready<Result<usize, RoutingError>>
where
    R: Rng,
{
    let service = context.route.services.latency();
    let router = LatencyRouting {
        args: arguments(context, service),
    };
    let (samples, minute) = snapshot(service, context.model_group);
    let selection = Selection {
        deployments: context.deployments,
        samples: &samples,
        stream: context.route.clients.is_some_and(|clients| clients.stream),
        // B365 already counted the request; a request it could not count holds the pinned fallback of no tokens
        input_tokens: context
            .route
            .request
            .facts
            .input_token_count
            .map_or(0, |count| i64::try_from(count).unwrap_or(i64::MAX)),
        minute: &minute,
    };
    ready(
        router
            .rank(&selection)
            .map(|ranking| ranking.choose(random))
            // an index past the pool is how the pipeline reaches its no-deployment error
            .map(|choice| choice.unwrap_or(context.deployments.len())),
    )
}

fn snapshot(service: Option<&LatencyObservations>, group: &str) -> (ModelGroupSamples, String) {
    if let Some(observations) = service {
        let samples = observations.samples(group);
        let minute = minute_key((observations.clock)());
        match (samples, minute) {
            (Ok(stored), Ok(current)) => return (stored, current),
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(%error, "the latency sample map is unreadable");
            }
        }
    }
    (
        ModelGroupSamples::default(),
        minute_label(SystemTime::now()),
    )
}

fn arguments(context: &StrategyContext<'_>, service: Option<&LatencyObservations>) -> RoutingArgs {
    if let Some(observations) = service
        && !context.dispatch.explicit_args
        && context.resolution.selector == context.dispatch.default_selector
    {
        return RoutingArgs {
            lowest_latency_buffer: observations.settings.lowest_latency_buffer,
            ttft_percentile: observations.settings.ttft_percentile,
        };
    }
    let args = service
        .and(context.resolution.selector)
        .and_then(|id| context.dispatch.selectors.get(id.0))
        .map_or(context.dispatch.args, |selector| selector.args);
    let latency = match args {
        SelectorArgs::Latency(arguments) => arguments,
        SelectorArgs::Fixed | SelectorArgs::Usage(_) => LatencyArgs::default(),
    };
    RoutingArgs {
        lowest_latency_buffer: latency.lowest_latency_buffer,
        ttft_percentile: latency.ttft_percentile,
    }
}
