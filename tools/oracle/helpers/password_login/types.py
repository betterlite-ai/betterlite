from datetime import datetime
from typing import Literal, NotRequired, TypedDict

from pydantic import JsonValue


class User(TypedDict):
    user_id: str
    user_role: str | None
    user_email: str | None
    password: str | None
    password_reset_required: bool
    last_breach_check_at: str | None


class Input(TypedDict):
    config: str
    env: dict[str, str]
    username: str
    password: str
    master: str | None
    row: User | None
    sso_ready: bool
    db_client: bool
    global_db: bool
    now: str
    breached: bool
    failure: str | None
    previous_failure: bool
    blocked: bool


class General(TypedDict):
    litellm_key_header_name: NotRequired[str | None]
    disable_env_credential_login: bool
    # ast-grep-ignore: no-long-names
    disable_password_login_when_sso_enabled: bool
    # ast-grep-ignore: no-long-names
    password_policy_check_breached_passwords: bool


class Settings(TypedDict):
    general_settings: General


class Where(TypedDict):
    user_id: str


class EmailMatch(TypedDict):
    equals: str
    mode: str


class EmailWhere(TypedDict):
    user_email: EmailMatch


class Write(TypedDict, total=False):
    password: str
    last_breach_check_at: datetime
    password_reset_required: bool


class Metadata(TypedDict):
    login_method: Literal["username_password"]
    password_reset_required: NotRequired[bool]


class KeyArgs(TypedDict):
    user_role: str | None
    duration: str
    key_max_budget: float | None
    spend: float
    user_id: str
    team_id: str
    models: NotRequired[list[str]]
    aliases: NotRequired[dict[str, str]]
    config: NotRequired[dict[str, str]]
    metadata: NotRequired[Metadata]
    allowed_routes: NotRequired[list[str] | None]


class KeyRequest(TypedDict):
    llm_router: None
    request_type: str
    user_id: str
    user_role: str | None
    duration: str
    key_max_budget: float | None
    spend: float
    team_id: str
    models: list[str]
    aliases: dict[str, str]
    config: dict[str, str]
    metadata: Metadata | None
    allowed_routes: list[str] | None


class Effect(TypedDict):
    effect: Literal["email", "admin", "rehash", "screen", "stamp", "key", "experimental"]
    email: NotRequired[str]
    user_id: NotRequired[str]
    breached: NotRequired[bool]
    at: NotRequired[str]
    request: NotRequired[KeyRequest]


class Failure(TypedDict):
    status: str
    param: str | None
    error_type: str
    code: str


class LoginView(TypedDict):
    user_id: str
    key: str
    user_email: str | None
    user_role: str | None
    login_method: Literal["sso", "username_password"]
    password_reset_required: bool


class Observation(TypedDict):
    warnings: list[str]
    cookie: JsonValue
    result: LoginView | None
    error: Failure | None
    effects: list[Effect]
    failed_counter: bool
