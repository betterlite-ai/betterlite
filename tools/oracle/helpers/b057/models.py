from datetime import datetime, timezone
from typing import Final, Literal, TypedDict

from pydantic import JsonValue, TypeAdapter

SALT_KEY: Final = "b057-oracle-salt"
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
ENCRYPTED_PREFIX: Final = "litellm_enc::"
FIXED_TIME: Final = datetime(2024, 1, 1, tzinfo=timezone.utc)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
CallbackType = Literal["success", "failure", "success_and_failure"]


class Caller(TypedDict):
    user_id: str
    user_role: str
    org_admin: bool


class Callback(TypedDict):
    callback_name: str
    callback_type: CallbackType | None
    callback_vars: dict[str, str]


class Call(TypedDict):
    operation: Literal["add", "delete"]
    database: bool
    team_id: str
    team: dict[str, JsonValue] | None
    caller: Caller
    litellm_changed_by: str | None
    callback: Callback
    refresh_fails: bool


class Input(TypedDict):
    calls: list[Call]


class Answer(TypedDict):
    status: int
    body: JsonValue
    metadata: JsonValue


class AddReply(TypedDict):
    status: str
    data: object


class ProxyFields(TypedDict):
    message: str
    type: str
    param: str
    code: str
