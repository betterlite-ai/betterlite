from datetime import datetime
from typing import Final, Literal, Protocol, TypeAlias, TypedDict, Unpack, runtime_checkable

import httpx
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.proxy.pass_through_endpoints import success_handler
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    anthropic_passthrough_logging_handler as anthropic_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    azure_speech_passthrough_logging_handler as azure_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    comprehend_medical_passthrough_logging_handler as comprehend_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    cursor_passthrough_logging_handler as cursor_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    deepgram_listen_passthrough_logging_handler as deepgram_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    fal_ai_passthrough_logging_handler as fal_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    gemini_passthrough_logging_handler as gemini_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    openai_passthrough_logging_handler as openai_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    tinyfish_passthrough_logging_handler as tinyfish_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    transcribe_passthrough_logging_handler as transcribe_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    typesafe_passthrough_logging_handler as typesafe_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    vertex_ai_live_passthrough_logging_handler as vertex_live_handler,
)
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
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
    def normalize_llm_passthrough_logging_payload(  # ast-grep-ignore: no-long-names
        self, **kwargs: Unpack[NormalizeCall]
    ) -> dict[str, JsonValue]: ...


class BranchHitError(Exception):
    def __init__(self, branch: str, response_body: JsonValue) -> None:
        self.branch = branch
        self.response_body = response_body


ProbeKind: TypeAlias = Literal["none", "object", "optional", "body", "sequence"]


class Probe:
    def __init__(self, branch: str, kind: ProbeKind = "none", key: str = "response_body") -> None:
        self.attribute = f"{branch}_passthrough_handler"
        self.branch = branch
        self.kind = kind
        self.key = key

    def __call__(self, **kwargs: JsonValue) -> JsonValue:
        if self.kind == "object":
            raise BranchHitError(self.branch, OBJECT.validate_python(kwargs[self.key]))
        if self.kind == "optional":
            raise BranchHitError(self.branch, OPTIONAL.validate_python(kwargs[self.key]))
        if self.kind == "body":
            raise BranchHitError(self.branch, BODY.validate_python(kwargs[self.key]))
        if self.kind == "sequence":
            raise BranchHitError(self.branch, SEQUENCE.validate_python(kwargs[self.key]))
        raise BranchHitError(self.branch, None)


GEMINI = gemini_handler.GeminiPassthroughLoggingHandler
VERTEX = vertex_handler.VertexPassthroughLoggingHandler
ANTHROPIC = anthropic_handler.AnthropicPassthroughLoggingHandler
CURSOR = cursor_handler.CursorPassthroughLoggingHandler
OPENAI = openai_handler.OpenAIPassthroughLoggingHandler
COMPREHEND = comprehend_handler.ComprehendMedicalPassthroughLoggingHandler
TINYFISH = tinyfish_handler.TinyFishPassthroughLoggingHandler
AZURE = azure_handler.AzureSpeechPassthroughLoggingHandler
TRANSCRIBE = transcribe_handler.TranscribePassthroughLoggingHandler
TYPESAFE = typesafe_handler.TypeSafePassthroughLoggingHandler
VERTEX_LIVE = vertex_live_handler.VertexAILivePassthroughLoggingHandler
DEEPGRAM = deepgram_handler.DeepgramListenPassthroughLoggingHandler
FAL = fal_handler.FalAIPassthroughLoggingHandler
COHERE_HANDLER = success_handler.cohere_passthrough_logging_handler

# LiteLLM reads each handler from a class attribute, so the subclass keeps the route predicates
VERTEX_LIVE_MESSAGES: Final = Probe("vertex_ai_live", "sequence", "websocket_messages")
DEEPGRAM_MESSAGES: Final = Probe("deepgram_listen", "sequence", "websocket_messages")
COHERE_PROBE: Final = Probe("cohere", "object")

SWAPS: Final = [
    (success_handler, GEMINI, Probe("gemini", "object")),
    (success_handler, VERTEX, Probe("vertex")),
    (success_handler, ANTHROPIC, Probe("anthropic", "object")),
    (openai_handler, OPENAI, Probe("openai", "object")),
    (success_handler, CURSOR, Probe("cursor", "object")),
    (comprehend_handler, COMPREHEND, Probe("comprehend_medical")),
    (success_handler, TINYFISH, Probe("tinyfish", "optional")),
    (azure_handler, AZURE, Probe("azure_speech", "body")),
    (success_handler, TRANSCRIBE, Probe("transcribe")),
    (typesafe_handler, TYPESAFE, Probe("typesafe", "object")),
    (vertex_live_handler, VERTEX_LIVE, VERTEX_LIVE_MESSAGES),
    (success_handler, DEEPGRAM, DEEPGRAM_MESSAGES),
    (success_handler, FAL, Probe("fal_ai", "object")),
]

NORMALIZE: Final = TypeAdapter(Normalizer, config=ARBITRARY)


def run(input_value: Input) -> dict[str, JsonValue]:
    for container, base_class, probe in SWAPS:
        members = {probe.attribute: probe}
        replacement = type("HandlerProbe", (base_class,), members)
        object.__setattr__(container, base_class.__name__, replacement)
    object.__setattr__(COHERE_HANDLER, "cohere_passthrough_handler", COHERE_PROBE)
    normalizer = NORMALIZE.validate_python(success_handler.PassThroughEndpointLogging())
    url_route = input_value["url_route"]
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
        normalizer.normalize_llm_passthrough_logging_payload(
            httpx_response=reply,
            response_body=input_value["response_body"],
            request_body={},
            logging_obj=logging_obj,
            url_route=url_route,
            result="",
            start_time=START,
            end_time=START,
            cache_hit=False,
            custom_llm_provider=input_value["custom_llm_provider"],
        )
    except BranchHitError as hit:
        return {"branch": hit.branch, "response_body": hit.response_body}
    return {"branch": None, "response_body": None}
