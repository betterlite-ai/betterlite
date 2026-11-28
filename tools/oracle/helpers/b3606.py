from collections.abc import Callable
from datetime import datetime
from types import ModuleType
from typing import Final, Protocol, TypedDict, Unpack, runtime_checkable

import httpx
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.proxy.pass_through_endpoints import success_handler
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    anthropic_passthrough_logging_handler as anthropic_handler,
    azure_speech_passthrough_logging_handler as azure_handler,
    cohere_passthrough_logging_handler as cohere_handler,
    comprehend_medical_passthrough_logging_handler as comprehend_handler,
    cursor_passthrough_logging_handler as cursor_handler,
    deepgram_listen_passthrough_logging_handler as deepgram_handler,
    fal_ai_passthrough_logging_handler as fal_handler,
    gemini_passthrough_logging_handler as gemini_handler,
    openai_passthrough_logging_handler as openai_handler,
    tinyfish_passthrough_logging_handler as tinyfish_handler,
    transcribe_passthrough_logging_handler as transcribe_handler,
    typesafe_passthrough_logging_handler as typesafe_handler,
    vertex_ai_live_passthrough_logging_handler as vertex_live_handler,
    vertex_passthrough_logging_handler as vertex_handler,
)
from pydantic import ConfigDict, JsonValue, TypeAdapter

START: Final = datetime.fromisoformat("2026-01-01T00:00:00+00:00")
ARBITRARY: Final = ConfigDict(arbitrary_types_allowed=True)
OBJECT: Final = TypeAdapter(dict[str, JsonValue])
OPTIONAL: Final = TypeAdapter(dict[str, JsonValue] | None)
BODY: Final = TypeAdapter(dict[str, JsonValue] | list[JsonValue] | None)
SEQUENCE: Final = TypeAdapter(list[JsonValue])


class Input(TypedDict):
    url_route: str
    custom_llm_provider: str | None
    response_body: dict[str, JsonValue] | list[JsonValue] | None


class NormalizeCall(TypedDict):
    httpx_response: httpx.Response
    response_body: dict[str, JsonValue] | list[JsonValue] | None
    request_body: dict[str, JsonValue]
    logging_obj: Logging
    url_route: str
    result: str
    start_time: datetime
    end_time: datetime
    cache_hit: bool
    custom_llm_provider: str | None


@runtime_checkable
class Normalizer(Protocol):
    def normalize(self, **kwargs: Unpack[NormalizeCall]) -> dict[str, JsonValue]: ...


class BranchHitError(Exception):
    def __init__(self, branch: str, response_body: JsonValue) -> None:
        super().__init__(branch)
        self.branch = branch
        self.response_body = response_body


class ObjectProbe:
    def __init__(self, branch: str, keyword: str) -> None:
        self.branch = branch
        self.keyword = keyword

    def __call__(self, **kwargs: JsonValue) -> JsonValue:
        body = OBJECT.validate_python(kwargs[self.keyword])
        raise BranchHitError(self.branch, body)


class OptionalProbe:
    def __init__(self, branch: str) -> None:
        self.branch = branch

    def __call__(self, **kwargs: JsonValue) -> JsonValue:
        body = OPTIONAL.validate_python(kwargs["response_body"])
        raise BranchHitError(self.branch, body)


class RawProbe:
    def __init__(self, branch: str) -> None:
        self.branch = branch

    def __call__(self, **kwargs: JsonValue) -> JsonValue:
        body = BODY.validate_python(kwargs["response_body"])
        raise BranchHitError(self.branch, body)


class SequenceProbe:
    def __init__(self, branch: str, keyword: str) -> None:
        self.branch = branch
        self.keyword = keyword

    def __call__(self, **kwargs: JsonValue) -> JsonValue:
        body = SEQUENCE.validate_python(kwargs[self.keyword])
        raise BranchHitError(self.branch, body)


class BranchProbe:
    def __init__(self, branch: str) -> None:
        self.branch = branch

    def __call__(self, **_kwargs: JsonValue) -> JsonValue:
        raise BranchHitError(self.branch, None)


INPUT: Final = TypeAdapter(Input)
NORMALIZE: Final = TypeAdapter(Normalizer, config=ARBITRARY)


def patched_normalizer() -> Normalizer:
    swaps: list[tuple[ModuleType, str, type[object], str, Callable[..., JsonValue]]] = [
        (
            success_handler,
            "GeminiPassthroughLoggingHandler",
            gemini_handler.GeminiPassthroughLoggingHandler,
            "gemini_passthrough_handler",
            ObjectProbe("gemini", "response_body"),
        ),
        (
            success_handler,
            "VertexPassthroughLoggingHandler",
            vertex_handler.VertexPassthroughLoggingHandler,
            "vertex_passthrough_handler",
            BranchProbe("vertex"),
        ),
        (
            success_handler,
            "AnthropicPassthroughLoggingHandler",
            anthropic_handler.AnthropicPassthroughLoggingHandler,
            "anthropic_passthrough_handler",
            ObjectProbe("anthropic", "response_body"),
        ),
        (
            success_handler,
            "CursorPassthroughLoggingHandler",
            cursor_handler.CursorPassthroughLoggingHandler,
            "cursor_passthrough_handler",
            ObjectProbe("cursor", "response_body"),
        ),
        (
            openai_handler,
            "OpenAIPassthroughLoggingHandler",
            openai_handler.OpenAIPassthroughLoggingHandler,
            "openai_passthrough_handler",
            ObjectProbe("openai", "response_body"),
        ),
        (
            comprehend_handler,
            "ComprehendMedicalPassthroughLoggingHandler",
            comprehend_handler.ComprehendMedicalPassthroughLoggingHandler,
            "comprehend_medical_passthrough_handler",
            BranchProbe("comprehend_medical"),
        ),
        (
            success_handler,
            "TinyFishPassthroughLoggingHandler",
            tinyfish_handler.TinyFishPassthroughLoggingHandler,
            "tinyfish_passthrough_handler",
            OptionalProbe("tinyfish"),
        ),
        (
            azure_handler,
            "AzureSpeechPassthroughLoggingHandler",
            azure_handler.AzureSpeechPassthroughLoggingHandler,
            "azure_speech_passthrough_handler",
            RawProbe("azure_speech"),
        ),
        (
            success_handler,
            "TranscribePassthroughLoggingHandler",
            transcribe_handler.TranscribePassthroughLoggingHandler,
            "transcribe_passthrough_handler",
            BranchProbe("transcribe"),
        ),
        (
            typesafe_handler,
            "TypeSafePassthroughLoggingHandler",
            typesafe_handler.TypeSafePassthroughLoggingHandler,
            "typesafe_passthrough_handler",
            ObjectProbe("typesafe", "response_body"),
        ),
        (
            vertex_live_handler,
            "VertexAILivePassthroughLoggingHandler",
            vertex_live_handler.VertexAILivePassthroughLoggingHandler,
            "vertex_ai_live_passthrough_handler",
            SequenceProbe("vertex_ai_live", "websocket_messages"),
        ),
        (
            success_handler,
            "DeepgramListenPassthroughLoggingHandler",
            deepgram_handler.DeepgramListenPassthroughLoggingHandler,
            "deepgram_listen_passthrough_handler",
            SequenceProbe("deepgram_listen", "websocket_messages"),
        ),
        (
            success_handler,
            "FalAIPassthroughLoggingHandler",
            fal_handler.FalAIPassthroughLoggingHandler,
            "fal_ai_passthrough_handler",
            ObjectProbe("fal_ai", "response_body"),
        ),
    ]
    for module, name, base, method, probe in swaps:
        object.__setattr__(module, name, type(f"Probe{name}", (base,), {method: probe}))
    object.__setattr__(
        success_handler.cohere_passthrough_logging_handler,
        "cohere_passthrough_handler",
        ObjectProbe("cohere", "response_body"),
    )
    instance = success_handler.PassThroughEndpointLogging()
    object.__setattr__(
        instance,
        "normalize",
        instance.normalize_llm_passthrough_logging_payload,
    )
    return NORMALIZE.validate_python(instance)


def branch_answer(normalizer: Normalizer, case: Input) -> dict[str, JsonValue]:
    url_route = case["url_route"]
    request = httpx.Request("POST", url_route)
    reply = httpx.Response(200, content=b"{}", request=request)
    logging_obj = Logging(
        model="",
        messages=None,
        stream=False,
        call_type="pass_through_endpoint",
        start_time=START,
        litellm_call_id="b3606-call",
        function_id="b3606",
    )
    try:
        normalizer.normalize(
            httpx_response=reply,
            response_body=case["response_body"],
            request_body={},
            logging_obj=logging_obj,
            url_route=url_route,
            result="",
            start_time=START,
            end_time=START,
            cache_hit=False,
            custom_llm_provider=case["custom_llm_provider"],
        )
    except BranchHitError as hit:
        return {"branch": hit.branch, "response_body": hit.response_body}
    return {"branch": None, "response_body": None}


def run(input_value: Input) -> dict[str, JsonValue]:
    case = INPUT.validate_python(input_value)
    return branch_answer(patched_normalizer(), case)
