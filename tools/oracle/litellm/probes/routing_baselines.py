import asyncio
import warnings
from collections.abc import Mapping
from datetime import UTC, datetime
from typing import Final, Literal

import httpx
import litellm
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.anthropic.prompt_cache_prediction import TokenCounter
from litellm.proxy.hooks.autorouter_baseline_cache import (
    AutoRouterBaselineCache,
    CapturedBaselineObservation,
    finalize_baseline_cache,
    invalidate_baseline_cache,
)
from litellm.router import Router
from litellm.router_strategy.complexity_router.complexity_router import ComplexityRouter
from litellm.types.router import BaselineRouteStamp
from litellm.types.utils import CallTypes, ModelResponse, Usage
from pydantic import Field, JsonValue
from typing_extensions import override

from probes.protocol import Millis, Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

SCOPE_PREFIX: Final = "autorouter-baseline:v3:"
MESSAGES_PATH: Final = "/v1/messages"
DEFAULT_BASE: Final = "https://api.anthropic.com"
MILLIS: Final = 1000
# one batch per counted request: the full body first, then the two prefixes, which must not exceed it
COUNT_BATCHES: Final = ((5000, 3000, 3000), (7000, 6000, 6000))
COUNT_FALLBACK: Final = 9000
StepKind = Literal["select", "retry", "finish", "invalidate"]


class DeploymentInput(Strict):
    model_name: str
    model: str
    id: str | None = None
    api_key: str | None = None
    api_base: str | None = None
    custom_llm_provider: str | None = None
    base_model: str | None = None
    info_base_model: str | None = None


class RouteInput(Strict):
    router_name: str
    baseline_model: str
    baseline_deployment_id: str


class StepInput(Strict):
    kind: StepKind
    status_code: int
    provider: str
    body: str
    now_millis: Millis = 0
    started_millis: Millis = 0
    completion_millis: Millis = 0
    session: str | None = None
    stream: bool = False
    complete_stream: bool = False
    cache_hit: bool = False
    router_model_id: str | None = None
    prompt_tokens: int = 0
    completion_tokens: int = 0
    reason: str = ""


class BaselineView(Strict):
    model: str
    deployment_id: str | None


class ObservationView(Strict):
    request_id: str
    started_millis: int
    available_millis: int
    outcome: str
    baseline_equivalent: bool
    minimum_cache_tokens: int
    reason: str | None
    prompt_tokens: int | None
    plan_total_tokens: int | None
    plan_prefix_tokens: list[int]


class CaptureView(Strict):
    scope_prefix: bool
    scope_length: int
    api_key: str
    session_id: str
    router_name: str
    baseline_model: str
    model: str
    prices_key: str | None
    observation: ObservationView


class StepView(Strict):
    capture: CaptureView | None = None
    observation: ObservationView | None = None


class Output(Strict):
    baseline: BaselineView | None = None
    steps: list[StepView] = Field(default_factory=list)


class ProbeClock:
    now: float = 0.0

    def __call__(self) -> float:
        return self.now


class ProbeCounter(TokenCounter):
    calls: int = 0

    @override
    async def __call__(self, model: str, api_key: str, body: Mapping[str, JsonValue]) -> int | None:
        index = self.calls
        self.calls += 1
        batch, offset = divmod(index, len(COUNT_BATCHES[0]))
        return COUNT_BATCHES[batch][offset] if batch < len(COUNT_BATCHES) else COUNT_FALLBACK


class RoutingBaselines(Operation):
    catalog: dict[str, dict[str, JsonValue]] = Field(default_factory=dict)
    deployments: list[DeploymentInput] = Field(default_factory=list)
    tiers: dict[str, list[str]] = Field(default_factory=dict)
    route: RouteInput | None = None
    caller_hash: str
    request_id: str
    steps: list[StepInput] = Field(default_factory=list)

    @override
    def run(self) -> Output:
        # LiteLLM warns about ReadOnly qualifiers while it builds its cost map; nothing compares them
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            return asyncio.run(run_scenario(self))


def observation_view(observation: CapturedBaselineObservation) -> ObservationView:
    captured = observation.observation
    plan = captured.plan
    usage = captured.usage
    return ObservationView(
        request_id=captured.request_id,
        started_millis=round(captured.started_at * MILLIS),
        available_millis=round(captured.available_at * MILLIS),
        outcome=captured.outcome,
        baseline_equivalent=captured.baseline_equivalent,
        minimum_cache_tokens=captured.minimum_cache_tokens,
        reason=captured.reason,
        prompt_tokens=None if usage is None else usage.prompt_tokens,
        plan_total_tokens=None if plan is None else plan.total_tokens,
        plan_prefix_tokens=[] if plan is None else [marker.prefix_tokens for marker in plan.breakpoints],
    )


def capture_view(capture: CapturedBaselineObservation) -> CaptureView:
    prices = capture.prices
    return CaptureView(
        scope_prefix=capture.scope.startswith(SCOPE_PREFIX),
        scope_length=len(capture.scope),
        api_key=capture.api_key,
        session_id=capture.session_id,
        router_name=capture.router_name,
        baseline_model=capture.baseline_model,
        model=capture.model,
        prices_key=None if prices is None else prices.get("key"),
        observation=observation_view(capture),
    )


def build_router(operation: RoutingBaselines) -> Router:
    litellm.model_cost = dict(operation.catalog)
    entries: list[dict[str, object]] = []
    for deployment in operation.deployments:
        optional = (
            ("api_key", deployment.api_key),
            ("api_base", deployment.api_base),
            ("custom_llm_provider", deployment.custom_llm_provider),
            ("base_model", deployment.base_model),
        )
        params: dict[str, object] = {
            "model": deployment.model,
            **{name: value for name, value in optional if value is not None},
        }
        info: dict[str, object] = {}
        if deployment.id is not None:
            info["id"] = deployment.id
        if deployment.info_base_model is not None:
            info["base_model"] = deployment.info_base_model
        entries.append({"model_name": deployment.model_name, "litellm_params": params, "model_info": info})
    return Router(model_list=entries)


def route_deployment(operation: RoutingBaselines) -> DeploymentInput | None:
    route = operation.route
    if route is None:
        return None
    for deployment in operation.deployments:
        if deployment.id == route.baseline_deployment_id:
            return deployment
    return None


def wire(operation: RoutingBaselines, step: StepInput, log: Logging) -> dict[str, object]:
    metadata: dict[str, object] = {"user_api_key_hash": operation.caller_hash}
    if operation.route is not None:
        metadata["_autorouter_baseline_route"] = BaselineRouteStamp(
            router_name=operation.route.router_name,
            baseline_model=operation.route.baseline_model,
            baseline_deployment_id=operation.route.baseline_deployment_id,
        )
    kwargs: dict[str, object] = {"litellm_logging_obj": log, "litellm_metadata": metadata}
    if step.session is not None:
        kwargs["litellm_session_id"] = step.session
    return kwargs


def router_params(step: StepInput) -> dict[str, object]:
    return {"litellm_metadata": {"model_info": {"id": step.router_model_id or ""}}}


def new_log(operation: RoutingBaselines, step: StepInput) -> tuple[Logging, dict[str, object]]:
    log = Logging(
        model="probe",
        messages=None,
        stream=False,
        call_type=CallTypes.anthropic_messages,
        start_time=datetime.fromtimestamp(step.started_millis / MILLIS, tz=UTC),
        litellm_call_id=operation.request_id,
        function_id="routing_baselines",
    )
    log.litellm_params = router_params(step)
    return log, wire(operation, step, log)


def details(operation: RoutingBaselines, step: StepInput) -> dict[str, object]:
    deployment = route_deployment(operation)
    base = DEFAULT_BASE if deployment is None else (deployment.api_base or DEFAULT_BASE)
    key = "" if deployment is None else (deployment.api_key or "")
    request = httpx.Request("POST", base + MESSAGES_PATH, headers={"x-api-key": key}, content=step.body.encode())
    return {
        "httpx_response": httpx.Response(step.status_code, request=request),
        "api_call_start_time": datetime.fromtimestamp(step.started_millis / MILLIS, tz=UTC),
        "completion_start_time": datetime.fromtimestamp(step.completion_millis / MILLIS, tz=UTC),
        "custom_llm_provider": step.provider,
        "stream": step.stream,
        "prompt_cache_response_complete": step.complete_stream,
        "cache_hit": step.cache_hit,
        "litellm_params": {"litellm_metadata": {"model_info": {"id": step.router_model_id or ""}}},
    }


def observed(log: Logging) -> StepView:
    observation = log.baseline_observation
    return StepView(observation=None if observation is None else observation_view(observation))


def require(current: Logging | None) -> Logging:
    if current is None:
        raise ProbeError("invalid_request", "the step needs a selected request")
    return current


async def apply(
    operation: RoutingBaselines,
    cache: AutoRouterBaselineCache,
    clock: ProbeClock,
    current: Logging | None,
    step: StepInput,
) -> tuple[StepView, Logging | None]:
    clock.now = step.now_millis / MILLIS
    match step.kind:
        case "select":
            log, kwargs = new_log(operation, step)
            await cache.async_pre_call_deployment_hook(kwargs, CallTypes.anthropic_messages)
            context = log.baseline_cache_context
            return StepView(capture=None if context is None else capture_view(context.capture)), log
        case "retry":
            log = require(current)
            await cache.async_pre_call_deployment_hook(wire(operation, step, log), CallTypes.anthropic_messages)
            return observed(log), log
        case "finish":
            log = require(current)
            log.litellm_params = router_params(step)
            log.model_call_details = details(operation, step)
            usage = Usage(
                prompt_tokens=step.prompt_tokens,
                completion_tokens=step.completion_tokens,
                total_tokens=step.prompt_tokens + step.completion_tokens,
            )
            await finalize_baseline_cache(log, ModelResponse(usage=usage))
            return observed(log), log
        case "invalidate":
            log = require(current)
            await invalidate_baseline_cache(log, step.reason)
            return observed(log), log


def resolve(router: Router, operation: RoutingBaselines) -> BaselineView | None:
    if not operation.tiers:
        return None
    config: dict[str, object] = {"tiers": dict(operation.tiers)}
    strategy = ComplexityRouter("probe-router", router, complexity_router_config=config)
    baseline = strategy.savings_baseline
    return None if baseline is None else BaselineView(model=baseline.model, deployment_id=baseline.deployment_id)


async def run_scenario(operation: RoutingBaselines) -> Output:
    router = build_router(operation)
    clock = ProbeClock()
    cache = AutoRouterBaselineCache(
        prisma_client=None, router=lambda: router, token_counter=ProbeCounter(), clock=clock
    )
    views: list[StepView] = []
    current: Logging | None = None
    for step in operation.steps:
        view, current = await apply(operation, cache, clock, current, step)
        views.append(view)
    return Output(baseline=resolve(router, operation), steps=views)
