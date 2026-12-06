import asyncio
import time
from typing import ClassVar, Final, Literal
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.complexity_router.complexity_router import (
    ClassificationOutcome,
    ComplexityRouter,
)
from litellm.router_strategy.complexity_router.config import ComplexityTier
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


class Step(Strict):
    advance_ms: int = 0


class Outcome(Strict):
    tier: str | None = None
    score: str | None = None
    signals: list[str] = Field(default_factory=list)
    cause: str | None = None
    cost: str | None = None
    cancelled: bool = False


class CallOut(Strict):
    model: str
    origin: str | None = None
    session_id: str | None = None
    logging_off: bool | None = None
    masked: JsonValue = None
    user_parts: list[str] = Field(default_factory=list)


class Output(Strict):
    outcomes: list[Outcome]
    calls: list[CallOut]


class CallArgs(BaseModel):
    model_config: ClassVar[ConfigDict] = ConfigDict(extra="ignore")

    model: str
    messages: list[dict[str, JsonValue]]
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


def call_out(args: CallArgs) -> CallOut:
    return CallOut(
        model=args.model,
        origin=text_field(args.metadata, "internal_call_origin"),
        session_id=args.litellm_session_id,
        logging_off=args.turn_off_message_logging,
        masked=args.proxy_server_request.get("originating_request_masked"),
        user_parts=part_kinds(args.messages),
    )


class ScriptedProvider:
    def __init__(self, replies: list[Reply]) -> None:
        self.replies: list[Reply] = list(replies)
        self.calls: list[CallOut] = []

    async def acompletion(self, **kwargs: object) -> FakeResponse:
        args = CallArgs.model_validate(kwargs)
        self.calls.append(call_out(args))
        if not self.replies:
            raise ValueError("the scripted classifier has no reply left")
        reply = self.replies.pop(0)
        if reply.timeout:
            raise TimeoutError("the classifier call timed out")
        if reply.tier is None:
            raise ValueError("the scripted classifier failed")
        cost = None if reply.cost is None else float(reply.cost)
        return FakeResponse(f'{{"tier": "{reply.tier}"}}', cost)


class ProbeRouter(ComplexityRouter):
    def classify(
        self,
        kind: Literal["llm", "heuristic_first", "hybrid"],
        prompt: str,
        request_kwargs: dict[str, object] | None,
        messages: list[dict[str, JsonValue]] | None,
    ) -> ClassificationOutcome:
        if kind == "heuristic_first":
            return asyncio.run(
                self._classify_heuristic_first(prompt, None, request_kwargs, messages)
            )
        if kind == "hybrid":
            return asyncio.run(self._classify_hybrid(prompt, None, request_kwargs, messages))
        return asyncio.run(
            self._llm_classifier_outcome(prompt, None, request_kwargs, messages)
        )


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
        router = ProbeRouter(
            model_name="probe",
            litellm_router_instance=Router(),
            complexity_router_config=self.probe_config(),
        )
        outcomes: list[Outcome] = []
        with patch.object(Router, "acompletion", provider.acompletion):
            for step in self.steps or [Step()]:
                if step.advance_ms:
                    time.sleep(step.advance_ms / 1000)
                outcome = router.classify(
                    self.kind, self.prompt, self.call_kwargs(), self.image_messages()
                )
                outcomes.append(
                    Outcome(
                        tier=_TIER.validate_python(outcome.tier).name,
                        score=None if outcome.score is None else f"{outcome.score:.6f}",
                        signals=list(outcome.signals),
                        cause=outcome.cause,
                        cost=(
                            None
                            if outcome.classifier_cost is None
                            else f"{outcome.classifier_cost:.6f}"
                        ),
                    )
                )
        return Output(outcomes=outcomes, calls=provider.calls)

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
        return {key: value for key, value in self.request_kwargs.items()}

    def image_messages(self) -> list[dict[str, JsonValue]] | None:
        return IMAGE_MESSAGES if self.inline_image else None
