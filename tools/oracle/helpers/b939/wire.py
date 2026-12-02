from typing import Final, Literal, Required, TypedDict

from pydantic import JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)
OBJECT: Final = TypeAdapter(dict[str, JsonValue])
TEXT: Final = TypeAdapter(str)
OPTIONAL_TEXT: Final = TypeAdapter(str | None)
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PROCESSING_MODULE: Final = "litellm.proxy.common_request_processing"


class CounterRequest(TypedDict):
    model: str
    prompt: str | None
    messages: list[dict[str, JsonValue]] | None
    contents: list[dict[str, JsonValue]] | None
    tools: list[dict[str, JsonValue]] | None
    system: JsonValue | None


COUNTER_REQUEST: Final = TypeAdapter(CounterRequest)


class Call(TypedDict):
    operation: Required[Literal["input_tokens", "compact"]]
    path: Required[str]
    body: Required[JsonValue]
    authorized: Required[bool]
    counter_tokens: Required[int]
    compact_reply: Required[JsonValue]
    compact_failure: Required[bool]


class Input(TypedDict):
    calls: list[Call]


class Counted(TypedDict):
    request: CounterRequest
    call_endpoint: bool


class Processed(TypedDict):
    data: dict[str, JsonValue]
    route_type: str
    model: str | None


class Answer(TypedDict):
    status: int
    body: JsonValue
    counted: list[Counted]
    processed: list[Processed]
    handled: int
