from typing import Final, NotRequired, TypedDict

from litellm.types.router import updateDeployment
from pydantic import JsonValue, TypeAdapter


class StoredInput(TypedDict):
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: dict[str, JsonValue]
    blocked: bool


class Input(TypedDict):
    stored: NotRequired[StoredInput | None]
    patch: dict[str, JsonValue]
    user_id: str | None
    user_role: str
    database: str
    storage: str
    config_model_ids: list[str]
    member: bool
    denial: str
    reload: str
    failure: str


class CredentialReport(TypedDict):
    present: bool
    unchanged: bool


class RowReport(TypedDict):
    model_name: str
    blocked: bool
    model_info: dict[str, JsonValue]
    params: list[str]
    credential: CredentialReport
    updated_by: str


class ErrorReport(TypedDict):
    kind: str
    status: int
    type: str | None
    param: str | None
    message: str


class AuditReport(TypedDict):
    called: bool
    changed_by: str | None
    before_model_name: str | None
    after_model_name: str | None


class Report(TypedDict):
    row: RowReport | None
    stored: RowReport | None
    error: ErrorReport | None
    rename: list[list[str]]
    audit: AuditReport
    reload_calls: int


JSON_OBJECT: Final = TypeAdapter(dict[str, JsonValue])
OPTIONAL_TEXT: Final = TypeAdapter(str | None)
TEXT: Final = TypeAdapter(str)
FLAG: Final = TypeAdapter(bool)
PATCH_ADAPTER: Final = TypeAdapter(updateDeployment)
