from datetime import datetime
from typing import Final, Protocol, TypeAlias, TypedDict, Unpack, runtime_checkable

import httpx
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.proxy._types import PassThroughEndpointLoggingResultValues
from litellm.proxy.pass_through_endpoints.upstream_usage_headers import UpstreamReportedUsage
from litellm.types.utils import Usage
from pydantic import ConfigDict, JsonValue, TypeAdapter

ARBITRARY: Final = ConfigDict(arbitrary_types_allowed=True)
OBJECT: Final = TypeAdapter(dict[str, JsonValue])
OPTIONAL_BODY: Final = TypeAdapter(dict[str, JsonValue] | None)
JSON_VALUE: Final = TypeAdapter(JsonValue)
DATETIME: Final = TypeAdapter(datetime)
TEXT: Final = TypeAdapter(str)
BOOL: Final = TypeAdapter(bool)
HTTPX_RESPONSE: Final = TypeAdapter(httpx.Response, config=ARBITRARY)
MARKER: Final = TypeAdapter(UpstreamReportedUsage)
USAGE: Final = TypeAdapter(Usage)
# ast-grep-ignore: no-long-names
DispatchResponse: TypeAlias = PassThroughEndpointLoggingResultValues

TINYFISH_NAMED: Final = frozenset(
    {"logging_obj", "response_body", "result", "start_time", "cache_hit"}
)
ASSEMBLY_NAMED: Final = frozenset(
    {
        "httpx_response",
        "response_body",
        "logging_obj",
        "url_route",
        "result",
        "start_time",
        "end_time",
        "cache_hit",
    }
)
TRANSCRIBE_NAMED: Final = ASSEMBLY_NAMED | {"request_body", "log"}
DISPATCH_NAMED: Final = frozenset(
    {
        "logging_obj",
        "standard_logging_response_object",
        "result",
        "start_time",
        "end_time",
        "cache_hit",
    }
)
NORMALIZE_NAMED: Final = ASSEMBLY_NAMED | {"request_body", "custom_llm_provider"}

RECORDS: Final[dict[str, JsonValue]] = {
    "tinyfish": None,
    "assembly": None,
    "transcribe": None,
    "dispatch": None,
}


class Payload(TypedDict):
    url: str
    request_method: str | None
    request_body: dict[str, JsonValue] | None
    response_body: dict[str, JsonValue] | None
    cost_per_request: float | None


class Input(TypedDict):
    url_route: str
    custom_llm_provider: str | None
    request_method: str
    request_headers: dict[str, str]
    response_headers: dict[str, str]
    status_code: int
    body: list[int] | None
    response_body: dict[str, JsonValue] | list[dict[str, JsonValue]] | None
    request_body: dict[str, JsonValue]
    result: str
    start_time: str
    end_time: str
    cache_hit: bool
    payload: Payload


class HandlerCall(TypedDict):
    httpx_response: httpx.Response
    response_body: dict[str, JsonValue] | list[dict[str, JsonValue]] | None
    logging_obj: Logging
    url_route: str
    result: str
    start_time: datetime
    end_time: datetime
    cache_hit: bool
    request_body: dict[str, JsonValue]
    passthrough_logging_payload: Payload
    custom_llm_provider: str | None


@runtime_checkable
class Completion(Protocol):
    def is_tinyfish_route(self, url_route: str, custom_llm_provider: str | None) -> bool: ...
    def is_assemblyai_route(self, url_route: str) -> bool: ...
    def is_azure_speech_route(self, custom_llm_provider: str | None) -> bool: ...

    async def pass_through_async_success_handler(  # ast-grep-ignore: no-long-names
        self, **kwargs: Unpack[HandlerCall]
    ) -> None: ...


INPUT: Final = TypeAdapter(Input)
PAYLOAD: Final = TypeAdapter(Payload)
COMPLETION: Final = TypeAdapter(Completion, config=ARBITRARY)


def time_text(moment: datetime) -> str:
    text = moment.isoformat()
    return text.replace("+00:00", "Z")


def skipped(kwargs: dict[str, JsonValue], named: frozenset[str]) -> dict[str, JsonValue]:
    rest = {key: value for key, value in kwargs.items() if key not in named}
    return OBJECT.validate_python(rest)
