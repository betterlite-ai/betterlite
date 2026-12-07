import asyncio
import time
import warnings
from collections.abc import Coroutine, Mapping
from typing import ClassVar, Final
from unittest.mock import patch

import httpx
import litellm.router_strategy.complexity_router.complexity_router as router_module
from litellm.litellm_core_utils.logging_worker import GLOBAL_LOGGING_WORKER
from litellm.proxy.pass_through_endpoints.llm_provider_handlers.typesafe_passthrough_logging_handler import (
    TypeSafePassthroughLoggingHandler,
)
from litellm.router import Router
from litellm.router_strategy.complexity_router.complexity_router import (
    ClassificationOutcome,
    ComplexityRouter,
)
from litellm.router_strategy.complexity_router.config import ComplexityTier
from litellm.types.decisions import ChoiceAnswer, DecisionsResponse, DecisionsUsage
from litellm.types.utils import StandardPassThroughResponseObject
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false, reportUnknownMemberType=false, reportUnusedCallResult=false

SETTLE_STEPS: Final = 10_000


class Definition(Strict):
    name: str
    description: str | None = None


class Reply(Strict):
    status: int = 200
    body: str | None = None
    pad_to_bytes: int | None = None
    timeout: bool = False
    hang: bool = False
    model: str | None = None
    choice: str | None = None
    confidence: str | None = None
    probabilities: dict[str, str] = Field(default_factory=dict)
    cost: str | None = None
    provider: str | None = None
    input_tokens: int | None = None
    output_tokens: int | None = None


class Step(Strict):
    advance_ms: int = 0
    cancel: bool = False


class Verdict(Strict):
    label: str
    probabilities: dict[str, str]
    confidence: str
    model: str
    cost: str | None = None
    provider: str


class Outcome(Strict):
    tier: str | None = None
    score: str | None = None
    signals: list[str] = Field(default_factory=list)
    cause: str | None = None
    cost: str | None = None
    cancelled: bool = False
    verdict: Verdict | None = None


class CallOut(Strict):
    kind: str
    url: str | None = None
    authorization: str | None = None
    model: str | None = None
    state: str | None = None
    questions: JsonValue = None
    timeout_millis: int
    metadata: JsonValue = None
    proxy_server_request: JsonValue = None
    turn_off_message_logging: bool | None = None
    session_id: str | None = None
    trace_id: str | None = None


class LogOut(Strict):
    model: str
    message_content: str
    call_type: str
    function_id: str
    trace_id: str | None = None
    session_id: str | None = None
    turn_off_message_logging: bool | None = None
    metadata: JsonValue = None
    user: str | None = None
    request_body_model: str
    url_route: str
    custom_llm_provider: str
    response_model: str | None = None
    status: int


class Output(Strict):
    outcomes: list[Outcome]
    calls: list[CallOut]
    logs: list[LogOut]


class HttpArgs(BaseModel):
    model_config: ClassVar[ConfigDict] = ConfigDict(extra="ignore")

    url: str
    body: dict[str, JsonValue] = Field(alias="json")
    headers: dict[str, str]
    timeout: float


class DecisionsArgs(BaseModel):
    model_config: ClassVar[ConfigDict] = ConfigDict(extra="ignore")

    model: str
    state: str
    questions: dict[str, JsonValue]
    timeout: float
    metadata: dict[str, JsonValue]
    proxy_server_request: dict[str, JsonValue]
    turn_off_message_logging: bool | None = None
    litellm_session_id: str | None = None
    litellm_trace_id: str | None = None


class LoggingAttrs(BaseModel):
    model_config: ClassVar[ConfigDict] = ConfigDict(from_attributes=True)

    messages: list[dict[str, JsonValue]] | None = None
    call_type: str
    function_id: str
    user: str | None = None


_HTTP_ARGS: Final = TypeAdapter(HttpArgs)
_DECISIONS_ARGS: Final = TypeAdapter(DecisionsArgs)
_LOGGING_ATTRS: Final = TypeAdapter(LoggingAttrs)
_PARAMS: Final = TypeAdapter(dict[str, JsonValue])


def tier_name(tier: ComplexityTier | str) -> str:
    return tier.value if isinstance(tier, ComplexityTier) else tier


def text(value: JsonValue) -> str | None:
    return value if isinstance(value, str) else None


def padded(reply: Reply) -> bytes:
    body = b"" if reply.body is None else reply.body.encode()
    if reply.pad_to_bytes is not None and len(body) < reply.pad_to_bytes:
        body += b" " * (reply.pad_to_bytes - len(body))
    return body


def decisions_response(reply: Reply) -> DecisionsResponse:
    if reply.choice is None:
        raise ValueError("the scripted deployment returned no tier")
    answer: Final = ChoiceAnswer(
        type="choice",
        choice=reply.choice,
        confidence=0.0 if reply.confidence is None else float(reply.confidence),
        probabilities={label: float(value) for label, value in reply.probabilities.items()},
    )
    usage: Final = (
        None
        if reply.input_tokens is None
        else DecisionsUsage(
            input_tokens=reply.input_tokens,
            output_tokens=0 if reply.output_tokens is None else reply.output_tokens,
        )
    )
    response: Final = DecisionsResponse(model=reply.model, answers={"tier": answer}, usage=usage)
    hidden: dict[str, object] = {}
    if reply.cost is not None:
        hidden["response_cost"] = float(reply.cost)
    if reply.provider is not None:
        hidden["custom_llm_provider"] = reply.provider
    response.set_hidden_params(hidden)
    return response


def advance(millis: int) -> None:
    time.sleep(millis / 1000)


def outcome_of(outcome: ClassificationOutcome) -> Outcome:
    verdict: Final = outcome.jev_verdict
    return Outcome(
        tier=tier_name(outcome.tier),
        score=None if outcome.score is None else f"{outcome.score:.6f}",
        signals=list(outcome.signals),
        cause=outcome.cause,
        cost=None if outcome.classifier_cost is None else f"{outcome.classifier_cost:.6f}",
        cancelled=False,
        verdict=None
        if verdict is None
        else Verdict(
            label=verdict.label,
            probabilities={label: f"{probability:.6f}" for label, probability in verdict.probabilities.items()},
            confidence=f"{verdict.confidence:.6f}",
            model=verdict.model,
            cost=None if verdict.cost is None else f"{verdict.cost:.6f}",
            provider=verdict.provider,
        ),
    )


class ScriptedTransport:
    def __init__(self, replies: list[Reply]) -> None:
        self.replies: list[Reply] = list(replies)
        self.calls: list[CallOut] = []
        self.release: asyncio.Event = asyncio.Event()

    async def post(self, url: str, **kwargs: object) -> httpx.Response:
        arguments: Final = _HTTP_ARGS.validate_python({"url": url, **kwargs})
        body: Final = arguments.body
        self.calls.append(
            CallOut(
                kind="http",
                url=arguments.url,
                authorization=arguments.headers.get("Authorization"),
                model=text(body.get("model")),
                state=text(body.get("state")),
                questions=body.get("questions"),
                timeout_millis=round(arguments.timeout * 1000),
            )
        )
        return await self.reply(arguments.url)

    async def adecisions(self, **kwargs: object) -> DecisionsResponse:
        arguments: Final = _DECISIONS_ARGS.validate_python(kwargs)
        self.calls.append(
            CallOut(
                kind="deployment",
                model=arguments.model,
                state=arguments.state,
                questions=arguments.questions,
                timeout_millis=round(arguments.timeout * 1000),
                metadata=arguments.metadata,
                proxy_server_request=arguments.proxy_server_request,
                turn_off_message_logging=arguments.turn_off_message_logging,
                session_id=arguments.litellm_session_id,
                trace_id=arguments.litellm_trace_id,
            )
        )
        return decisions_response(await self.next_reply())

    async def reply(self, url: str) -> httpx.Response:
        reply: Final = await self.next_reply()
        return httpx.Response(
            status_code=reply.status,
            content=padded(reply),
            request=httpx.Request("POST", url),
        )

    async def next_reply(self) -> Reply:
        reply: Final = self.replies.pop(0) if self.replies else Reply()
        if reply.hang:
            await self.release.wait()
        if reply.timeout:
            raise TimeoutError("the scripted Jev call timed out")
        return reply


class LoggingRecorder:
    def __init__(self) -> None:
        self.records: list[LogOut] = []

    def handle(self, **kwargs: object) -> dict[str, object]:
        response: Final = kwargs.get("httpx_response")
        if not isinstance(response, httpx.Response):
            raise ValueError("the passthrough handler needs an httpx response")
        attrs: Final = _LOGGING_ATTRS.validate_python(kwargs.get("logging_obj"))
        params: Final = _PARAMS.validate_python(kwargs.get("litellm_params"))
        request_body: Final = _PARAMS.validate_python(kwargs.get("request_body"))
        response_body: Final = _PARAMS.validate_python(kwargs.get("response_body"))
        url_route: Final = kwargs.get("url_route")
        request_model: Final = request_body.get("model")
        message: Final = attrs.messages[0].get("content") if attrs.messages else None
        trace_id: Final = params.get("litellm_trace_id")
        session_id: Final = params.get("litellm_session_id")
        turn_off: Final = params.get("turn_off_message_logging")
        self.records.append(
            LogOut(
                model=f"typesafe/{request_model}",
                message_content=message if isinstance(message, str) else "",
                call_type=attrs.call_type,
                function_id=attrs.function_id,
                trace_id=trace_id if isinstance(trace_id, str) else None,
                session_id=session_id if isinstance(session_id, str) else None,
                turn_off_message_logging=turn_off if isinstance(turn_off, bool) else None,
                metadata=params.get("metadata"),
                user=attrs.user,
                request_body_model=request_model if isinstance(request_model, str) else "",
                url_route=url_route if isinstance(url_route, str) else "",
                custom_llm_provider="typesafe",
                response_model=text(response_body.get("model")),
                status=response.status_code,
            )
        )
        return {"result": StandardPassThroughResponseObject(response=""), "kwargs": {}}

    def enqueue(self, handlers: Coroutine[object, object, None]) -> None:
        handlers.close()


async def settle(transport: ScriptedTransport, calls: int) -> None:
    for _ in range(SETTLE_STEPS):
        if len(transport.calls) >= calls:
            return
        await asyncio.sleep(0)


class ClientFactory:
    def __init__(self, transport: ScriptedTransport) -> None:
        self.transport = transport

    def __call__(self, _provider: object) -> ScriptedTransport:
        return self.transport


class ProbeRouter(ComplexityRouter):
    async def jev_outcome(
        self,
        prompt: str,
        request_kwargs: dict[str, object] | None,
    ) -> ClassificationOutcome:
        return await self._jev_classifier_outcome(prompt, None, request_kwargs, None)


class JevClassifier(Operation):
    model: str = "jev-latest"
    instructions: str | None = None
    timeout_ms: int = 3000
    cooldown_millis: str = "30000"
    circuit_breaker_enabled: bool = True
    deployment_name: str | None = None
    api_key: str | None = None
    api_base: str | None = None
    env_api_key: str | None = None
    env_api_base: str | None = None
    prompt: str = ""
    request_kwargs: dict[str, JsonValue] | None = None
    tiers: dict[str, list[str]] = Field(default_factory=dict)
    tier_definitions: list[Definition] | None = None
    fallback_tier: str | None = None
    replies: list[Reply] = Field(default_factory=list)
    steps: list[Step] = Field(default_factory=list)

    @override
    def run(self) -> Output:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            return self.collect()

    def collect(self) -> Output:
        transport: Final = ScriptedTransport(self.replies)
        recorder: Final = LoggingRecorder()
        litellm_router: Final = Router()
        with (
            patch.object(router_module, "get_async_httpx_client", ClientFactory(transport)),
            patch.object(router_module, "get_secret_str", self.secret),
            patch.object(litellm_router, "adecisions", transport.adecisions),
            patch.object(TypeSafePassthroughLoggingHandler, "typesafe_passthrough_handler", recorder.handle),
            patch.object(GLOBAL_LOGGING_WORKER, "ensure_initialized_and_enqueue", recorder.enqueue),
        ):
            router: Final = ProbeRouter(
                model_name="probe",
                litellm_router_instance=litellm_router,
                complexity_router_config=self.probe_config(),
            )
            outcomes: Final = asyncio.run(self.drive(router, transport))
        return Output(outcomes=outcomes, calls=transport.calls, logs=recorder.records)

    def secret(self, name: str) -> str | None:
        if name == "TYPESAFE_API_KEY":
            return self.env_api_key
        if name == "TYPESAFE_API_BASE":
            return self.env_api_base
        return None

    async def drive(self, router: ProbeRouter, transport: ScriptedTransport) -> list[Outcome]:
        outcomes: list[Outcome] = []
        for step in self.steps or [Step()]:
            if step.advance_ms:
                advance(step.advance_ms)
            target: Final = len(transport.calls) + 1
            task: Final[asyncio.Task[ClassificationOutcome]] = asyncio.create_task(
                router.jev_outcome(self.prompt, self.call_kwargs())
            )
            if step.cancel:
                await settle(transport, target)
                task.cancel()
            try:
                outcome: Final = await task
            except asyncio.CancelledError:
                outcomes.append(Outcome(cancelled=True))
            else:
                outcomes.append(outcome_of(outcome))
        transport.release.set()
        return outcomes

    def probe_config(self) -> dict[str, object]:
        config: dict[str, object] = {
            "tiers": {tier: list(models) for tier, models in self.tiers.items()},
            "classifier_type": "jev",
            "jev_classifier_config": self.jev_config(),
            "classifier_fallback": "heuristic",
        }
        if self.tier_definitions is not None:
            config["tier_definitions"] = [
                {"name": definition.name, "description": definition.description}
                for definition in self.tier_definitions
            ]
            if self.fallback_tier is not None:
                config["fallback_tier"] = self.fallback_tier
        return config

    def jev_config(self) -> dict[str, object]:
        config: dict[str, object] = {
            "model": self.model,
            "timeout_ms": self.timeout_ms,
            "circuit_breaker_enabled": self.circuit_breaker_enabled,
            "circuit_breaker_cooldown_seconds": float(self.cooldown_millis) / 1000,
        }
        if self.instructions is not None:
            config["instructions"] = self.instructions
        if self.deployment_name is not None:
            config["deployment_name"] = self.deployment_name
        if self.api_key is not None:
            config["api_key"] = self.api_key
        if self.api_base is not None:
            config["api_base"] = self.api_base
        return config

    def call_kwargs(self) -> dict[str, object] | None:
        if self.request_kwargs is None:
            return None
        return dict(self.request_kwargs.items())
