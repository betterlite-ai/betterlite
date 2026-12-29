from typing import Final

from pydantic import ConfigDict, JsonValue, TypeAdapter, with_config
from typing_extensions import NotRequired, TypedDict

from betterlite.types.utils import ServerToolUse


class WireMessage(TypedDict):
    role: str
    content: NotRequired[JsonValue]
    function_call: NotRequired[JsonValue]
    tool_calls: NotRequired[list[JsonValue] | None]
    audio: NotRequired[JsonValue]
    images: NotRequired[list[JsonValue] | None]
    annotations: NotRequired[list[JsonValue] | None]
    reasoning_content: NotRequired[JsonValue]
    thinking_blocks: NotRequired[list[JsonValue] | None]
    refusal: NotRequired[JsonValue]
    provider_specific_fields: NotRequired[dict[str, JsonValue] | None]


class WireChoice(TypedDict):
    index: int
    message: WireMessage
    finish_reason: NotRequired[str | None]
    logprobs: NotRequired[JsonValue]
    provider_specific_fields: NotRequired[dict[str, JsonValue] | None]


class WireUsage(TypedDict):
    cache_creation_input_tokens: NotRequired[int | None]
    cache_read_input_tokens: NotRequired[int | None]
    inference_geo: NotRequired[str | None]
    speed: NotRequired[str | None]
    prompt_tokens: NotRequired[int]
    completion_tokens: NotRequired[int]
    total_tokens: NotRequired[int]
    cost: NotRequired[float | None]
    server_tool_use: NotRequired[ServerToolUse | None]
    prompt_tokens_details: NotRequired[dict[str, JsonValue] | None]
    completion_tokens_details: NotRequired[dict[str, JsonValue] | None]


@with_config(ConfigDict(extra="allow"))
class WireResponse(TypedDict):
    object: str


class WireChat(TypedDict):
    id: str
    created: int
    model: str
    object: str
    choices: list[WireChoice]
    usage: NotRequired[WireUsage]
    system_fingerprint: NotRequired[str | None]
    service_tier: NotRequired[str | None]
    moderation: NotRequired[JsonValue]


@with_config(ConfigDict(extra="allow"))
class WireDelta(TypedDict):
    content: NotRequired[JsonValue]
    role: NotRequired[str | None]
    function_call: NotRequired[JsonValue]
    tool_calls: NotRequired[list[JsonValue] | None]
    audio: NotRequired[JsonValue]
    images: NotRequired[list[JsonValue] | None]
    annotations: NotRequired[list[JsonValue] | None]
    reasoning_content: NotRequired[JsonValue]
    reasoning_items: NotRequired[list[JsonValue] | None]
    thinking_blocks: NotRequired[list[JsonValue] | None]
    provider_specific_fields: NotRequired[dict[str, JsonValue] | None]


@with_config(ConfigDict(extra="allow"))
class WireStreamChoice(TypedDict):
    index: int
    delta: WireDelta
    finish_reason: NotRequired[str | None]
    logprobs: NotRequired[JsonValue]


@with_config(ConfigDict(extra="allow"))
class WireChunk(TypedDict):
    id: str
    created: int
    model: str
    object: str
    choices: NotRequired[list[WireStreamChoice]]
    hidden_params: NotRequired[dict[str, JsonValue]]
    service_tier: NotRequired[str | None]
    usage: NotRequired[WireUsage]
    system_fingerprint: NotRequired[str | None]
    provider_specific_fields: NotRequired[dict[str, JsonValue] | None]


RESPONSE: Final[TypeAdapter[WireResponse]] = TypeAdapter(WireResponse)
CHAT: Final[TypeAdapter[WireChat]] = TypeAdapter(WireChat)
CHUNK: Final[TypeAdapter[WireChunk]] = TypeAdapter(WireChunk)
