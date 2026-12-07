from collections.abc import Awaitable, Callable
from typing import Final, Literal, Required, TypeAlias, TypedDict

from fastapi import Request
from litellm.proxy._types import UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]

Method: TypeAlias = Literal["get", "save", "test"]
Role: TypeAlias = Literal["proxy_admin", "proxy_admin_viewer"]
Probe: TypeAlias = Literal["healthy", "error", "build_error"]


class Call(TypedDict, total=False):
    method: Required[Method]
    role: Role
    body: JsonValue
    persisted_row: JsonValue
    file_general_settings: dict[str, JsonValue]
    db: bool
    store_model_in_db: bool
    audit: bool
    probe: Probe
    probe_message: str
    changed_by: str
    environment: dict[str, str]


class Input(TypedDict):
    calls: list[Call]


class AuditData(TypedDict):
    action: str
    changed_by: str | None
    changed_by_api_key: str | None
    table_name: str
    object_id: str
    before_value: str | None
    updated_values: str | None


class Answer(TypedDict):
    status: int
    body: JsonValue
    stored: JsonValue
    invalidated: int
    audit: list[JsonValue]
    probe: dict[str, int]


class Output(TypedDict):
    calls: list[Answer]
