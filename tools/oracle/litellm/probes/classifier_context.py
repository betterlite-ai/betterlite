import asyncio
from collections.abc import Mapping, Sequence
from typing import Final, Literal
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.complexity_router.complexity_router import ComplexityRouter
from litellm.types.llms.openai import ChatCompletionImageObject
from litellm.types.utils import ModelResponse
from pydantic import Field, JsonValue
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false, reportUnknownMemberType=false

MODEL_NAME: Final = "classifier-context"
EFFICIENT_TIER: Final = "SIMPLE"
CAPABLE_TIER: Final = "COMPLEX"
EFFICIENT_MODEL: Final = "probe-efficient"
CAPABLE_MODEL: Final = "probe-capable"
DEFAULT_VISION_MODEL: Final = "gpt-4o"
DEFAULT_MAX_IMAGES: Final = 1
BASE_THRESHOLD: Final = 0.5


class MarkerInput(Strict):
    open: str
    close: str


class VisionInput(Strict):
    enabled: bool
    max_images: int
    model: str
    model_declares_vision_support: bool


class ImageUrlOut(Strict):
    url: str


class ImageOut(Strict):
    type: Literal["image_url"]
    image_url: ImageUrlOut


class Output(Strict):
    user_payload: str
    caller_system_prompt: str | None
    opening_task: str
    latest_follow_up: str | None
    images: list[ImageOut]


class TaskAsks(Strict):
    opening_task: str
    latest_follow_up: str | None


class ClassifierCallArgs(Strict):
    model: str
    messages: list[dict[str, JsonValue]]
    response_format: dict[str, JsonValue]
    max_tokens: int
    stream: bool
    timeout: float
    num_retries: int
    disable_fallbacks: bool
    metadata: dict[str, JsonValue]
    proxy_server_request: dict[str, JsonValue]
    turn_off_message_logging: bool | None


class ClassifierCallCapturedError(Exception):
    def __init__(self, call: ClassifierCallArgs) -> None:
        super().__init__("the classifier call was captured")
        self.call: ClassifierCallArgs = call


# the capability classifier's acompletion call, captured instead of sent: its task turns are the asks
class ClassifierCall:
    async def acompletion(self, **kwargs: object) -> ModelResponse:
        raise ClassifierCallCapturedError(ClassifierCallArgs.model_validate(kwargs))


def image_out(image: ChatCompletionImageObject) -> ImageOut:
    image_url = image["image_url"]
    url = image_url if isinstance(image_url, str) else image_url["url"]
    return ImageOut(type="image_url", image_url=ImageUrlOut(url=url))


def text_content(content: JsonValue) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        for part in content:
            if not isinstance(part, dict):
                continue
            text = part.get("text")
            if part.get("type") == "text" and isinstance(text, str):
                return text
    raise ProbeError("invalid_request", "the classifier call user content is not text")


def asks_from_call(call: ClassifierCallArgs) -> TaskAsks:
    user_texts: list[str] = []
    for message in call.messages:
        if message.get("role") != "user":
            continue
        user_texts.append(text_content(message.get("content")))
    if not user_texts:
        raise ProbeError("invalid_request", "the classifier call carries no user message")
    latest_follow_up = user_texts[1] if len(user_texts) > 1 else None
    return TaskAsks(opening_task=user_texts[0], latest_follow_up=latest_follow_up)


class ProbeRouter(ComplexityRouter):
    def context_payload(
        self,
        prompt: str,
        system_prompt: str | None,
        request_kwargs: Mapping[str, object],
        messages: Sequence[Mapping[str, object]] | None,
    ) -> tuple[str, str | None, list[ImageOut]]:
        payload = self._classifier_context_payload(
            prompt, system_prompt, request_kwargs, messages
        )
        caller = self._classifier_caller_constraints(system_prompt, request_kwargs)
        images = [image_out(image) for image in self._classifier_image_parts(messages)]
        return payload, caller, images

    def task_asks(
        self,
        prompt: str,
        request_kwargs: Mapping[str, object],
        messages: Sequence[Mapping[str, object]] | None,
    ) -> TaskAsks:
        capture = ClassifierCall()
        with patch.object(Router, "acompletion", capture.acompletion):
            try:
                _ = asyncio.run(
                    self._classify_with_capability_llm(
                        prompt, request_kwargs, messages
                    )
                )
            except ClassifierCallCapturedError as captured:
                return asks_from_call(captured.call)
        raise ProbeError("invalid_request", "the classifier call was not captured")


class ClassifierContext(Operation):
    prompt: str = ""
    system_prompt: str | None = None
    messages: list[dict[str, JsonValue]] = Field(default_factory=list)
    request_kwargs: dict[str, JsonValue] | None = None
    reminder_markers: list[MarkerInput] | None = None
    vision: VisionInput | None = None
    classifier_context_window_size: int | None = None
    classifier_context_budget_chars: int | None = None
    classifier_context_per_turn_chars: int | None = None
    classifier_context_include_assistant_turns: bool | None = None

    @override
    def run(self) -> Output:
        router = self.probe_router()
        messages = self.messages
        request_kwargs = self.request_kwargs or {}
        payload, caller, images = router.context_payload(
            self.prompt, self.system_prompt, request_kwargs, messages or None
        )
        asks = router.task_asks(self.prompt, request_kwargs, messages or None)
        return Output(
            user_payload=payload,
            caller_system_prompt=caller,
            opening_task=asks.opening_task,
            latest_follow_up=asks.latest_follow_up,
            images=images,
        )

    def probe_router(self) -> ProbeRouter:
        config = self.probe_config()
        return ProbeRouter(
            model_name=MODEL_NAME,
            litellm_router_instance=Router(),
            complexity_router_config=config,
        )

    def probe_config(self) -> Mapping[str, object]:
        config: dict[str, object] = {
            "tiers": {
                EFFICIENT_TIER: [EFFICIENT_MODEL],
                CAPABLE_TIER: [CAPABLE_MODEL],
            },
            "classifier_type": "capability",
            "capability_classifier_config": {
                "efficient_tier": EFFICIENT_TIER,
                "capable_tier": CAPABLE_TIER,
                "base_threshold": BASE_THRESHOLD,
            },
            "classifier_llm_config": self.probe_llm_config(),
        }
        if self.reminder_markers:
            config["reminder_markers"] = [
                {"open": pair.open, "close": pair.close} for pair in self.reminder_markers
            ]
        if self.classifier_context_window_size is not None:
            config["classifier_context_window_size"] = self.classifier_context_window_size
        if self.classifier_context_budget_chars is not None:
            config["classifier_context_budget_chars"] = self.classifier_context_budget_chars
        if self.classifier_context_per_turn_chars is not None:
            config["classifier_context_per_turn_chars"] = self.classifier_context_per_turn_chars
        if self.classifier_context_include_assistant_turns is not None:
            config["classifier_context_include_assistant_turns"] = (
                self.classifier_context_include_assistant_turns
            )
        return config

    def probe_llm_config(self) -> Mapping[str, object]:
        if self.vision is None:
            return {
                "model": DEFAULT_VISION_MODEL,
                "vision": {"enabled": False, "max_images": DEFAULT_MAX_IMAGES},
            }
        return {
            "model": self.vision.model,
            "vision": {
                "enabled": self.vision.enabled,
                "max_images": self.vision.max_images,
            },
        }
