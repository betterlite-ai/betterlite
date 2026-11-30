from collections.abc import Awaitable, Callable
from typing import Final, Literal, Required, TypeAlias, TypedDict

from fastapi import Request, Response
from litellm.proxy._types import UserAPIKeyAuth
from pydantic import ConfigDict, JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)
TEXT: Final = TypeAdapter(str)
OPTIONAL_TEXT: Final = TypeAdapter(str | None)
OPTIONAL_FLOAT: Final = TypeAdapter(float | None)
OPTIONAL_INT: Final = TypeAdapter(int | None)
PICTURE: Final = TypeAdapter(Response, config=ConfigDict(arbitrary_types_allowed=True))
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PROCESSING_MODULE: Final = "litellm.proxy.common_request_processing"

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]


class Caller(TypedDict):
    metadata: dict[str, JsonValue]


class Call(TypedDict, total=False):
    route: Required[Literal["list", "retrieve", "content"]]
    vector_store_id: Required[str]
    file_id: Required[str]
    query: str
    alias: bool
    headers: list[tuple[str, str]]
    body: JsonValue
    registry: list[dict[str, JsonValue]] | None
    require_managed_files: bool
    caller: Caller
    reply: JsonValue
    reply_headers: list[tuple[str, str]]


class Input(TypedDict):
    calls: list[Call]


class Settings(TypedDict):
    user_model: str | None
    user_temperature: float | None
    user_request_timeout: float | None
    user_max_tokens: int | None
    user_api_base: str | None
    version: str | None


class Processed(TypedDict):
    data: dict[str, JsonValue]
    route_type: str
    model: str | None
    settings: Settings


class Answer(TypedDict):
    status: int
    body: JsonValue
    headers: dict[str, str]
    processed: list[Processed]
