import asyncio
from collections.abc import Callable, Coroutine, Mapping, Sequence
from typing import Final, Literal, TypeAlias
from unittest.mock import patch

import litellm
from litellm.exceptions import BadRequestError
from litellm.router import Router
from litellm.router_strategy.complexity_router import complexity_router
from litellm.router_strategy.complexity_router.complexity_router import ComplexityRouter
from litellm.types.router import PreRoutingHookResponse
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true
# pyright: reportMissingTypeStubs=false, reportUnusedCallResult=false

Hook: TypeAlias = Callable[..., Coroutine[object, object, PreRoutingHookResponse]]
_MODALITY: Hook = TypeAdapter(Hook).validate_python(
    ComplexityRouter.__dict__["_gate_response_modality"]
)
_HEALTH: Hook = TypeAdapter(Hook).validate_python(
    ComplexityRouter.__dict__["_gate_response_health"]
)
_FIT: Callable[..., object] = TypeAdapter(Callable[..., object]).validate_python(
    complexity_router.__dict__["_RequestContextFit"]
)
_MAP: Final = TypeAdapter(dict[str, JsonValue])
_JSON: Final = TypeAdapter(JsonValue)
BUFFER: Final = 0.95
BOOKKEEPING: Final = (
    "_target_order",
    "_excluded_deployment_ids",
    "_retry_skipped_deployment_ids",
)


class DeploymentInput(Strict):
    group: str
    model: str | None
    supports_vision: bool | None


class WindowInput(Strict):
    window: int | None
    has_unknown: bool


class FitInput(Strict):
    facts: dict[str, WindowInput]
    needed: int | None


class ResponseInput(Strict):
    model: str
    routing_decision: dict[str, JsonValue] | None
    session_affinity_ttl_seconds: int | None


class ProbeRecord(Strict):
    group: str
    health_check_probe: bool
    messages: int | None
    native_input: JsonValue | None
    request_kwargs: dict[str, JsonValue]


class ErrorOutput(Strict):
    status_code: int
    error_type: str
    code: str | None
    message: str


class Output(Strict):
    model: str
    routing_decision: dict[str, JsonValue] | None
    session_affinity_ttl_seconds: int | None
    litellm_params: dict[str, JsonValue] | None
    request_kwargs: dict[str, JsonValue]
    probes: list[ProbeRecord]
    error: ErrorOutput | None


class ProbeRouter:
    def __init__(self, deployments: list[DeploymentInput]) -> None:
        self.groups: dict[str, list[DeploymentInput]] = {}
        for deployment in deployments:
            self.groups.setdefault(deployment.group, []).append(deployment)

    def get_model_list(self, model_name: str) -> list[dict[str, JsonValue]] | None:
        deployments = self.groups.get(model_name)
        if deployments is None:
            return None
        return [self._row(deployment) for deployment in deployments]

    def _row(self, deployment: DeploymentInput) -> dict[str, JsonValue]:
        params: dict[str, JsonValue] = {"model": deployment.model or deployment.group}
        info: dict[str, JsonValue] = {}
        if deployment.supports_vision is not None:
            info["supports_vision"] = deployment.supports_vision
        return {"litellm_params": params, "model_info": info}


class ProbeVision:
    def __init__(self, vision: dict[str, bool]) -> None:
        self.vision: dict[str, bool] = vision

    def supports(self, model: str) -> bool:
        return self.vision.get(model, False)

    def disabled(self, model: str) -> bool:
        return self.vision.get(model) is False


class ProbeEligibility:
    def __init__(self, answers: dict[str, str]) -> None:
        self.answers: dict[str, str] = answers
        self.calls: list[ProbeRecord] = []

    async def can_serve(
        self,
        model: str,
        request_kwargs: dict[str, JsonValue],
        *,
        messages: Sequence[Mapping[str, object]] | None,
        parent_otel_span: object,
        health_check_probe: bool,
        **extra: object,
    ) -> list[dict[str, JsonValue]]:
        _ = parent_otel_span
        kwargs = dict(request_kwargs)
        for key in BOOKKEEPING:
            kwargs.pop(key, None)
        self.calls.append(
            ProbeRecord(
                group=model,
                health_check_probe=health_check_probe,
                messages=None if messages is None else len(messages),
                native_input=_JSON.validate_python(extra.get("input")),
                request_kwargs=_MAP.validate_python(kwargs),
            )
        )
        answer = self.answers.get(model)
        if answer == "no_healthy":
            raise BadRequestError(
                message="no healthy deployment", model=model, llm_provider=""
            )
        if answer == "unknown":
            raise RuntimeError("the probe failed")
        return [{}]


class ComplexityPlacementGates(Operation):
    gate: Literal["modality", "health"]
    modality_routing: bool
    modality_pin_override: bool
    plugins: bool
    plan_mode_min_tier: str | None
    tiers: dict[str, JsonValue]
    default_model: str | None
    deployments: list[DeploymentInput]
    vision: dict[str, bool]
    resolved: list[dict[str, JsonValue]]
    native_input: JsonValue | None
    request_kwargs: dict[str, JsonValue]
    fit: FitInput
    response: ResponseInput
    answers: dict[str, str]

    @override
    def run(self) -> Output:
        router = Router()
        probe_router = ProbeRouter(self.deployments)
        object.__setattr__(router, "get_model_list", probe_router.get_model_list)
        eligibility = ProbeEligibility(self.answers)
        object.__setattr__(
            router, "async_get_healthy_deployments", eligibility.can_serve
        )
        complexity = ComplexityRouter(
            model_name="probe",
            litellm_router_instance=router,
            complexity_router_config=self._configured(),
        )
        if self.plugins:
            object.__setattr__(complexity.config, "plugins", [None])
        vision = ProbeVision(self.vision)
        kwargs = dict(self.request_kwargs)
        fit = _FIT(self._facts(), self.fit.needed, BUFFER)
        response = PreRoutingHookResponse.model_validate(
            {
                "model": self.response.model,
                "messages": [],
                "routing_decision": self.response.routing_decision,
                "session_affinity_ttl_seconds": self.response.session_affinity_ttl_seconds,
                "litellm_params": None,
            }
        )
        with (
            patch.object(litellm.utils, "supports_vision", vision.supports),
            patch.object(
                litellm.utils, "is_vision_explicitly_disabled", vision.disabled
            ),
        ):
            try:
                updated = asyncio.run(self._gate(complexity, response, kwargs, fit))
            except BadRequestError as error:
                return Output(
                    model=self.response.model,
                    routing_decision=None,
                    session_affinity_ttl_seconds=None,
                    litellm_params=None,
                    request_kwargs=_MAP.validate_python(kwargs),
                    probes=eligibility.calls,
                    error=ErrorOutput(
                        status_code=error.status_code,
                        error_type=type(error).__name__,
                        code=error.code,
                        message=error.message,
                    ),
                )
        decision = (
            None
            if updated.routing_decision is None
            else _MAP.validate_python(updated.routing_decision)
        )
        params = (
            None
            if updated.litellm_params is None
            else _MAP.validate_python(updated.litellm_params)
        )
        return Output(
            model=updated.model,
            routing_decision=decision,
            session_affinity_ttl_seconds=updated.session_affinity_ttl_seconds,
            litellm_params=params,
            request_kwargs=_MAP.validate_python(kwargs),
            probes=eligibility.calls,
            error=None,
        )

    async def _gate(
        self,
        complexity: ComplexityRouter,
        response: PreRoutingHookResponse,
        kwargs: dict[str, JsonValue],
        fit: object,
    ) -> PreRoutingHookResponse:
        if self.gate == "modality":
            return await _MODALITY(complexity, response, [], self.resolved, kwargs, fit, None)
        return await _HEALTH(
            complexity, response, [], self.native_input, self.resolved, kwargs, fit, None
        )

    def _configured(self) -> dict[str, object]:
        return {
            "tiers": self.tiers,
            "default_model": self.default_model,
            "modality_routing": self.modality_routing,
            "modality_pin_override": self.modality_pin_override,
            "plan_mode_min_tier": self.plan_mode_min_tier,
            "deployment_affinity": False,
            "max_tokens_from_tier_model": False,
        }

    def _facts(self) -> dict[str, tuple[int | None, bool]]:
        return {
            model: (fact.window, fact.has_unknown)
            for model, fact in self.fit.facts.items()
        }
