from typing import Final, Literal, NotRequired, TypedDict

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
