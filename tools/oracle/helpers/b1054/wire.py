from collections.abc import Awaitable, Callable
from typing import Final, Literal, TypeAlias, TypedDict

from fastapi import Request
from litellm.proxy._types import UserAPIKeyAuth
from pydantic import BaseModel, JsonValue, TypeAdapter
from typing_extensions import Required

JSON: Final = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]

SdkReply: TypeAlias = Literal["job", "none", "error"]
RouterReply: TypeAlias = Literal["absent", "job", "none"]
HookReply: TypeAlias = Literal["absent", "job", "other"]


class Caller(TypedDict, total=False):
    allowed_model_region: Literal["eu", "us"]


class ErrorSpec(TypedDict):
    message: str
    status: int


class Call(TypedDict, total=False):
    job_id: Required[str]
    alias: bool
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


class JobAnswer(BaseModel):
    id: str
    status: str


class ErrorAnswer(BaseModel):
    message: str
    type: str
    param: str | None
    code: str


JOB: Final = TypeAdapter(JobAnswer)
ERROR: Final = TypeAdapter(ErrorAnswer)


class Answer(TypedDict):
    status: int
    job: JsonValue | None
    error: JsonValue | None
    headers: dict[str, str]
    sdk: JsonValue | None
    executor: JsonValue | None
    success: dict[str, JsonValue] | None
    failure: dict[str, JsonValue] | None
