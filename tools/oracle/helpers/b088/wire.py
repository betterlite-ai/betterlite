from typing import Final, Literal, Required, TypeAlias, TypedDict

from litellm.proxy._types import UserAPIKeyAuth
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)
TEXT: Final = TypeAdapter(str)

SdkReply: TypeAlias = Literal["job", "page", "none", "error"]
RouterReply: TypeAlias = Literal["absent", "job", "page", "none"]
HookReply: TypeAlias = Literal["absent", "job", "other"]


class Caller(TypedDict, total=False):
    allowed_model_region: Literal["eu", "us"]


class ErrorSpec(TypedDict):
    message: str
    status: int


class Call(TypedDict, total=False):
    method: Required[str]
    path: Required[str]
    body: str
    query: str
    config: list[JsonValue] | None
    caller: Caller
    require_managed_files: bool
    managed: bool | None
    sdk: SdkReply
    sdk_error: ErrorSpec
    router: RouterReply
    call_id: str
    hook: HookReply
    hook_error: ErrorSpec


class Input(TypedDict):
    calls: list[Call]


# FastAPI's 422 entries carry input, ctx and url; LiteLLM's proxy handler sends only these three
class Issue(BaseModel):
    type: str
    loc: list[JsonValue]
    msg: str


class Validation(BaseModel):
    detail: list[Issue]


class ErrorBody(BaseModel):
    error: JsonValue


class SuccessBody(BaseModel):
    id: str | None = None
    status: str | None = None
    training_file: str | None = None
    model_config = ConfigDict(extra="allow")


VALIDATION: Final = TypeAdapter(Validation)
ERROR_BODY: Final = TypeAdapter(ErrorBody)
SUCCESS: Final = TypeAdapter(SuccessBody)


class Answer(TypedDict):
    status: int
    validation: JsonValue | None
    error: JsonValue | None
    job: JsonValue | None
    page: JsonValue | None
    headers: dict[str, str]
    sdk: JsonValue | None
    executor: JsonValue | None
    success: dict[str, JsonValue] | None
    failure: dict[str, JsonValue] | None
    statuses: list[dict[str, JsonValue]]


def caller_of(call: Call) -> UserAPIKeyAuth:
    caller = call.get("caller")
    region = None if caller is None else caller.get("allowed_model_region")
    return UserAPIKeyAuth(user_id="oracle", allowed_model_region=region)
