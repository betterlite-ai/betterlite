from typing import Final, Literal, NotRequired, TypedDict

from litellm.proxy._types import UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

ROUTE: Final = "/v1/chat/completions"
VALIDATED_FIELDS: Final = ("user_id", "team_id", "end_user_id", "project_id", "models")
JSON_OBJECT: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


class WarningCall(TypedDict):
    custom_auth_configured: bool
    run_common_checks: bool


class PostScript(TypedDict):
    post_enabled: NotRequired[bool]
    run_common_checks: NotRequired[bool]
    end_user_id: NotRequired[bool]
    end_user_row: NotRequired[bool]
    end_user_budget_exceeded: NotRequired[bool]
    access_denied: NotRequired[bool]
    expiry: NotRequired[str | None]
    models: NotRequired[list[str]]
    free: NotRequired[bool]
    key_model_max_budget: NotRequired[bool]
    token: NotRequired[str | None]
    user_id: NotRequired[str | None]
    user_budget: NotRequired[dict[str, float] | None]
    end_user_model_max_budget: NotRequired[bool]
    project_id: NotRequired[str | None]
    project_row: NotRequired[bool]
    start_metadata: NotRequired[bool]


class Call(TypedDict):
    function: Literal["log_flags", "validate_result", "post_checks"]
    warning_calls: NotRequired[list[WarningCall]]
    reservation_calls: NotRequired[list[bool]]
    responses: NotRequired[list[JsonValue]]
    post: NotRequired[PostScript]


class RaisedView(TypedDict):
    type: str
    code: str
    param: str | None
    message: str


class TokenView(TypedDict):
    user_model_max_budget: JsonValue
    project_metadata: JsonValue
    project_alias: JsonValue


class PostAnswer(TypedDict):
    calls: list[str]
    token: TokenView
    raised: RaisedView | None


class LogFlagsAnswer(TypedDict):
    warning_messages: list[str | None]
    reservation_messages: list[str | None]


class OutcomeView(TypedDict):
    accepted: bool
    fields: dict[str, JsonValue | None] | None
    error_type: str | None
    code: str | None
    param: str | None
    authentication_prefix: bool


class ValidateAnswer(TypedDict):
    outcomes: list[OutcomeView]


Answer = LogFlagsAnswer | ValidateAnswer | PostAnswer


def build_token(script: PostScript) -> UserAPIKeyAuth:
    end_user_budget: dict[str, JsonValue] = {"gpt-4": 3.0}
    fields: dict[str, JsonValue] = {
        "token": script.get("token"),
        "user_id": script.get("user_id"),
        "end_user_id": "eu-1" if script.get("end_user_id") is True else None,
        "expires": script.get("expiry"),
        "end_user_model_max_budget": (
            end_user_budget
            if script.get("end_user_model_max_budget") is True
            else None
        ),
        "project_id": script.get("project_id"),
        "project_metadata": None,
        "project_alias": None,
    }
    if script.get("key_model_max_budget") is True:
        key_budget: dict[str, JsonValue] = {"gpt-4": 5.0}
        fields["model_max_budget"] = key_budget
    if script.get("project_id") is not None and script.get("start_metadata") is True:
        metadata: dict[str, JsonValue] = {"who": "keep"}
        fields["project_metadata"] = metadata
        fields["project_alias"] = "old"
    return UserAPIKeyAuth.model_validate(fields)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
