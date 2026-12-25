import re
from datetime import datetime
from typing import Final, Literal, NotRequired, Protocol, TypedDict

from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.llms.openai import LiteLLMBatchCreateRequest
from litellm.types.utils import LiteLLMBatch
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
BATCH_ID: Final = re.compile("litellm_batch_[0-9a-f]{32}")
REQUEST_ID: Final = re.compile(r"(batch_req_|req_)[0-9a-f]{24}")


class Operation(BaseModel):
    model_config = ConfigDict(extra="forbid")

    op: Literal["create", "cancel", "fail_abandoned"]
    principal: UserAPIKeyAuth
    request: LiteLLMBatchCreateRequest | None = None
    input_file_id: str | None = None
    model: str | None = None
    provider: str | None = None
    request_tags: list[str] | None = None
    batch_id: str | None = None
    batch: LiteLLMBatch | None = None


class Script(BaseModel):
    model_config = ConfigDict(extra="forbid", protected_namespaces=())

    content: str = ""
    wall: list[float] = []
    utc_now: str = "2026-11-17T12:00:00+00:00"
    unified_batch_id: str = "litellm_batch_unified"
    batch: LiteLLMBatch | None = None
    cas: list[bool] = []
    answers: list[dict[str, JsonValue] | None] = []
    uploads: list[str] = []
    completion_window_seconds: int = 86400


class Input(BaseModel):
    model_config = ConfigDict(extra="forbid")

    operation: Operation
    script: Script = Script()


class UpdatedBefore(TypedDict):
    lt: datetime


class Unchanged(TypedDict):
    status: str
    updated_at: NotRequired[UpdatedBefore]


class ProxyExceptionFields(Protocol):
    def to_dict(self) -> dict[str, JsonValue]: ...


class Answer(BaseModel):
    model_config = ConfigDict(extra="allow")
