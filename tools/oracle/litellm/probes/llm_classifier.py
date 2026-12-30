import asyncio
import time
from functools import partial
from typing import ClassVar, Final, Literal
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.complexity_router.complexity_router import (
    ClassificationOutcome,
    ComplexityRouter,
)
from litellm.router_strategy.complexity_router.config import ComplexityTier
from litellm.router_utils.add_retry_fallback_headers import get_hidden_params_dict
from litellm.types.llms.openai import ResponsesAPIResponse
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false, reportUnknownMemberType=false, reportUnusedCallResult=false

JUDGE_MODEL: Final = "gpt-4o"
IMAGE_MESSAGES: Final = TypeAdapter(list[dict[str, JsonValue]]).validate_json(
    '[{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]}]'
)
_TIER: Final = TypeAdapter(ComplexityTier)


class Reply(Strict):
    tier: str | None = None
    cost: str | None = None
    timeout: bool = False
    hang: bool = False


class Step(Strict):
    advance_ms: int = 0
    detach: bool = False


class Outcome(Strict):
    tier: str | None = None
    score: str | None = None
    signals: list[str] = Field(default_factory=list)
    cause: str | None = None
    cost: str | None = None
    cancelled: bool = False


Leg = Literal["acompletion", "aresponses"]


class RouterFacts(Strict):
    leg: Leg
    stream: bool
    timeout: str
    num_retries: int
    disable_fallbacks: bool
    max_tokens: int | None = None
    max_output_tokens: int | None = None
    reasoning_effort: str | None = None
    trace_id: str | None = None
    keys: list[str]


class CallOut(Strict):
    model: str
    origin: str | None = None
    session_id: str | None = None
    logging_off: bool | None = None
    masked: JsonValue = None
    user_parts: list[str] = Field(default_factory=list)
    router: RouterFacts


class Output(Strict):
    outcomes: list[Outcome]
    calls: list[CallOut]


class CallArgs(BaseModel):
    model_config: ClassVar[ConfigDict] = ConfigDict(extra="ignore")

    stream: bool
    timeout: float
    num_retries: int
    disable_fallbacks: bool
    max_tokens: int | None = None
    max_output_tokens: int | None = None
    reasoning_effort: str | None = None
    model: str
    messages: list[dict[str, JsonValue]] = Field(default_factory=list)
    input_items: list[JsonValue] = Field(default_factory=list, alias="input")
    metadata: dict[str, JsonValue]
    proxy_server_request: dict[str, JsonValue]
    turn_off_message_logging: bool | None
    litellm_session_id: str | None = None
    litellm_trace_id: str | None = None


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


def scripted_response(leg: Leg, content: str, cost: str | None) -> FakeResponse | ResponsesAPIResponse:
    price = None if cost is None else float(cost)
    if leg == "acompletion":
        return FakeResponse(content, price)
    response = ResponsesAPIResponse(
        id="resp-classifier",
        created_at=1,
        output=[{"type": "message", "content": [{"type": "output_text", "text": content}]}],
    )
    if price is not None:
        get_hidden_params_dict(response)["response_cost"] = price
    return response


def text_field(values: dict[str, JsonValue], key: str) -> str | None:
    value = values.get(key)
    return value if isinstance(value, str) else None


def part_kinds(messages: list[dict[str, JsonValue]]) -> list[str]:
    user = next((message for message in messages if message.get("role") == "user"), None)
    content = user.get("content") if user is not None else None
    if isinstance(content, str):
        return ["text"]
    if not isinstance(content, list):
        return []
    kinds: list[str] = []
    for part in content:
        if not isinstance(part, dict):
            continue
        kind = part.get("type")
        if isinstance(kind, str):
            kinds.append(kind)
    return kinds


def input_part_kinds(items: list[JsonValue]) -> list[str]:
    item = items[-1] if items else None
    if not isinstance(item, dict):
        return []
    content = item.get("content")
    if not isinstance(content, list):
        return []
    kinds: list[str] = []
    for part in content:
        if not isinstance(part, dict):
            continue
        kind = part.get("type")
        if isinstance(kind, str):
            kinds.append(kind)
    return kinds


def call_parts(args: CallArgs) -> list[str]:
    return input_part_kinds(args.input_items) if args.input_items else part_kinds(args.messages)


def router_facts(leg: Leg, args: CallArgs, keys: list[str]) -> RouterFacts:
    return RouterFacts(
        leg=leg,
        stream=args.stream,
        timeout=f"{args.timeout:.3f}",
        num_retries=args.num_retries,
        disable_fallbacks=args.disable_fallbacks,
        max_tokens=args.max_tokens,
        max_output_tokens=args.max_output_tokens,
        reasoning_effort=args.reasoning_effort,
        trace_id=args.litellm_trace_id,
        keys=keys,
    )


def call_out(args: CallArgs, router: RouterFacts) -> CallOut:
    return CallOut(
        model=args.model,
        origin=text_field(args.metadata, "internal_call_origin"),
        session_id=args.litellm_session_id,
        logging_off=args.turn_off_message_logging,
        masked=args.proxy_server_request.get("originating_request_masked"),
        user_parts=call_parts(args),
        router=router,
    )


class ScriptedProvider:
    def __init__(self, replies: list[Reply]) -> None:
        self.replies: list[Reply] = list(replies)
        self.calls: list[CallOut] = []
        self.release: asyncio.Event = asyncio.Event()

    async def answer(self, leg: Leg, **kwargs: object) -> FakeResponse | ResponsesAPIResponse:
        args = CallArgs.model_validate(kwargs)
        self.calls.append(call_out(args, router_facts(leg, args, sorted(kwargs))))
        if not self.replies:
            raise ValueError("the scripted classifier has no reply left")
        reply = self.replies.pop(0)
        if reply.hang:
            await self.release.wait()
        if reply.timeout:
            raise TimeoutError("the classifier call timed out")
        if reply.tier is None:
            raise ValueError("the scripted classifier failed")
        return scripted_response(leg, f'{{"tier": "{reply.tier}"}}', reply.cost)


class ProbeRouter(ComplexityRouter):
    async def classify_outcome(
        self,
        kind: Literal["llm", "heuristic_first", "hybrid"],
        prompt: str,
        request_kwargs: dict[str, object] | None,
        messages: list[dict[str, JsonValue]] | None,
    ) -> ClassificationOutcome:
        if kind == "heuristic_first":
            return await self._classify_heuristic_first(prompt, None, request_kwargs, messages)
        if kind == "hybrid":
            return await self._classify_hybrid(prompt, None, request_kwargs, messages)
        return await self._llm_classifier_outcome(prompt, None, request_kwargs, messages)


def outcome_of(outcome: ClassificationOutcome) -> Outcome:
    return Outcome(
        tier=_TIER.validate_python(outcome.tier).name,
        score=None if outcome.score is None else f"{outcome.score:.6f}",
        signals=list(outcome.signals),
        cause=outcome.cause,
        cost=None if outcome.classifier_cost is None else f"{outcome.classifier_cost:.6f}",
    )


def advance(millis: int) -> None:
    time.sleep(millis / 1000)


class LlmClassifier(Operation):
    kind: Literal["llm", "heuristic_first", "hybrid"] = "llm"
    threshold: str | None = None
    margin: str | None = None
    cooldown_millis: str = "30000"
    code_weight: str = "0.3"
    simple_weight: str = "0.0"
    prompt: str = ""
    inline_image: bool = False
    request_kwargs: dict[str, JsonValue] | None = None
    replies: list[Reply] = Field(default_factory=list)
    steps: list[Step] = Field(default_factory=list)

    @override
    def run(self) -> Output:
        provider = ScriptedProvider(self.replies)
        litellm_router = Router()
        router = ProbeRouter(
            model_name="probe",
            litellm_router_instance=litellm_router,
            complexity_router_config=self.probe_config(),
        )
        with (
            patch.object(litellm_router, "acompletion", partial(provider.answer, "acompletion")),
            patch.object(litellm_router, "aresponses", partial(provider.answer, "aresponses")),
        ):
            outcomes = asyncio.run(self.drive(router, provider))
        return Output(outcomes=outcomes, calls=provider.calls)

    async def drive(self, router: ProbeRouter, provider: ScriptedProvider) -> list[Outcome]:
        steps = self.steps or [Step()]
        results: list[Outcome | None] = [None] * len(steps)
        pending: list[tuple[int, asyncio.Task[ClassificationOutcome]]] = []
        for index, step in enumerate(steps):
            if step.advance_ms:
                advance(step.advance_ms)
            task = asyncio.create_task(
                router.classify_outcome(self.kind, self.prompt, self.call_kwargs(), self.image_messages())
            )
            if step.detach:
                # let the call reach its provider await, then keep it in flight
                await asyncio.sleep(0)
                pending.append((index, task))
            else:
                results[index] = outcome_of(await task)
        provider.release.set()
        for index, task in pending:
            results[index] = outcome_of(await task)
        return [result for result in results if result is not None]

    def probe_config(self) -> dict[str, object]:
        tiers: dict[str, object] = {
            "SIMPLE": ["probe-simple"],
            "MEDIUM": ["probe-medium"],
            "COMPLEX": ["probe-complex"],
            "REASONING": ["probe-reasoning"],
        }
        llm_config: dict[str, object] = {
            "model": JUDGE_MODEL,
            "vision": {"enabled": self.inline_image, "max_images": 1},
            "timeout_ms": 3000,
            "circuit_breaker_enabled": True,
            "circuit_breaker_cooldown_seconds": float(self.cooldown_millis) / 1000,
        }
        config: dict[str, object] = {
            "tiers": tiers,
            "classifier_type": self.kind,
            "classifier_llm_config": llm_config,
            "dimension_weights": {
                "codePresence": float(self.code_weight),
                "simpleIndicators": float(self.simple_weight),
            },
            "code_keywords": ["api"],
            "simple_keywords": ["hello"],
        }
        if self.threshold is not None:
            config["heuristic_first_max_tier"] = self.threshold
        if self.margin is not None:
            config["hybrid_boundary_margin"] = float(self.margin)
        return config

    def call_kwargs(self) -> dict[str, object] | None:
        if self.request_kwargs is None:
            return None
        return dict(self.request_kwargs.items())

    def image_messages(self) -> list[dict[str, JsonValue]] | None:
        return IMAGE_MESSAGES if self.inline_image else None
