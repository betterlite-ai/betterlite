import asyncio
from collections.abc import Mapping
from typing import ClassVar, Final, Literal
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.complexity_router.complexity_router import (
    ClassificationOutcome,
    ComplexityRouter,
)
from litellm.router_strategy.complexity_router.config import ComplexityTier
from litellm.types.utils import StandardLoggingRoutingDecision
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.llm_classifier import RouterFacts, router_facts
from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false, reportUnknownMemberType=false, reportUnusedCallResult=false

_DECISION: Final = TypeAdapter(StandardLoggingRoutingDecision)
_MAP: Final = TypeAdapter(dict[str, JsonValue])
_TIER: Final = TypeAdapter(ComplexityTier)


class Reply(Strict):
    content: str = ""
    cost: str | None = None


class ForecastOut(Strict):
    crux: str
    primary_rule: str
    capability_boundary: str
    p_solve: str
    threshold: str


class Outcome(Strict):
    tier: str | None = None
    signals: list[str] = Field(default_factory=list)
    cause: str | None = None
    cost: str | None = None
    forecast: ForecastOut | None = None


class CallOut(Strict):
    metadata: dict[str, JsonValue]
    session_id: str | None = None
    logging_off: bool | None = None
    request: dict[str, JsonValue]
    router: RouterFacts


class Output(Strict):
    outcome: Outcome | None = None
    calls: list[CallOut]
    decision: dict[str, JsonValue] | None = None


class CallArgs(BaseModel):
    model_config: ClassVar[ConfigDict] = ConfigDict(extra="ignore")

    metadata: dict[str, JsonValue]
    proxy_server_request: dict[str, JsonValue]
    turn_off_message_logging: bool | None = None
    litellm_session_id: str | None = None


class FakeMessage:
    def __init__(self, content: str) -> None:
        self.content: str = content


class FakeChoice:
    def __init__(self, content: str) -> None:
        self.message: FakeMessage = FakeMessage(content)


class FakeResponse:
    def __init__(self, content: str, cost: float | None) -> None:
        self.choices: list[FakeChoice] = [FakeChoice(content)]
        self._hidden_params: dict[str, JsonValue] = {} if cost is None else {"response_cost": cost}


class ScriptedProvider:
    def __init__(self, reply: Reply) -> None:
        self.reply: Reply = reply
        self.calls: list[CallOut] = []

    async def acompletion(self, **kwargs: object) -> FakeResponse:
        args = CallArgs.model_validate(kwargs)
        self.calls.append(call_out(args, router_facts("acompletion", kwargs)))
        cost = None if self.reply.cost is None else float(self.reply.cost)
        return FakeResponse(self.reply.content, cost)


class ProbeRouter(ComplexityRouter):
    async def classify_outcome(
        self, prompt: str, request_kwargs: dict[str, object] | None
    ) -> ClassificationOutcome:
        return await self._capability_classifier_outcome(prompt, request_kwargs, None)


class RedactingRouter(Router):
    def redact(
        self,
        request_kwargs: Mapping[str, object],
        decision: StandardLoggingRoutingDecision,
    ) -> StandardLoggingRoutingDecision:
        return self._redact_prompt_text_if_needed(request_kwargs, decision)


def call_out(args: CallArgs, router: RouterFacts) -> CallOut:
    return CallOut(
        metadata=args.metadata,
        session_id=args.litellm_session_id,
        logging_off=args.turn_off_message_logging,
        request=args.proxy_server_request,
        router=router,
    )


def forecast_out(outcome: ClassificationOutcome) -> ForecastOut | None:
    forecast = outcome.capability_forecast
    if forecast is None:
        return None
    return ForecastOut(
        crux=forecast.verdict.crux,
        primary_rule=forecast.verdict.primary_rule,
        capability_boundary=forecast.verdict.capability_boundary,
        p_solve=f"{forecast.verdict.p_solve:.6f}",
        threshold=f"{forecast.threshold:.6f}",
    )


def outcome_of(outcome: ClassificationOutcome) -> Outcome:
    return Outcome(
        tier=_TIER.validate_python(outcome.tier).name,
        signals=list(outcome.signals),
        cause=outcome.cause,
        cost=None if outcome.classifier_cost is None else f"{outcome.classifier_cost:.6f}",
        forecast=forecast_out(outcome),
    )


class CapabilityClassifier(Operation):
    function: Literal["classify", "decision"] = "classify"
    max_output_tokens: int = 4096
    prompt: str = ""
    request_kwargs: dict[str, JsonValue] | None = None
    reply: Reply = Field(default_factory=Reply)
    decision: dict[str, JsonValue] = Field(default_factory=dict)

    @override
    def run(self) -> Output:
        if self.function == "decision":
            return Output(calls=[], decision=self.redacted())
        return self.classify()

    def classify(self) -> Output:
        provider = ScriptedProvider(self.reply)
        litellm_router = Router()
        router = ProbeRouter(
            model_name="probe",
            litellm_router_instance=litellm_router,
            complexity_router_config=self.probe_config(),
        )
        with patch.object(litellm_router, "acompletion", provider.acompletion):
            outcome = asyncio.run(router.classify_outcome(self.prompt, self.call_kwargs()))
        return Output(outcome=outcome_of(outcome), calls=provider.calls)

    def redacted(self) -> dict[str, JsonValue]:
        router = RedactingRouter()
        decision = _DECISION.validate_python(self.decision)
        kwargs = {} if self.request_kwargs is None else dict(self.request_kwargs)
        return _MAP.validate_python(dict(router.redact(kwargs, decision)))

    def probe_config(self) -> dict[str, object]:
        return {
            "tiers": {
                "SIMPLE": ["probe-simple"],
                "MEDIUM": ["probe-medium"],
                "COMPLEX": ["probe-complex"],
                "REASONING": ["probe-reasoning"],
            },
            "classifier_type": "capability",
            "classifier_llm_config": {
                "model": "gpt-4o",
                "vision": {"enabled": False, "max_images": 1},
                "timeout_ms": 3000,
                "circuit_breaker_enabled": False,
                "circuit_breaker_cooldown_seconds": 30.0,
            },
            "capability_classifier_config": {
                "efficient_tier": "SIMPLE",
                "capable_tier": "COMPLEX",
                "base_threshold": 0.5,
                "threshold_step": 0.0,
                "max_output_tokens": self.max_output_tokens,
                "response_format": "json_schema",
            },
        }

    def call_kwargs(self) -> dict[str, object] | None:
        return None if self.request_kwargs is None else dict(self.request_kwargs)
