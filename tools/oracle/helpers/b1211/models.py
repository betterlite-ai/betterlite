from typing import Literal, TypedDict

from pydantic import JsonValue

PROXY_MODULE = "litellm.proxy.proxy_server"

UserRole = Literal[
    "proxy_admin", "proxy_admin_viewer", "org_admin", "internal_user",
    "internal_user_viewer", "team", "customer",
]
Failure = Literal["http", "proxy", "runtime"]


class CallerCase(TypedDict):
    user_id: str | None
    user_role: UserRole | None
    api_key: str | None


class MemberCase(TypedDict):
    user_id: str | None
    user_email: str | None
    role: Literal["admin", "user"]


class TeamCase(TypedDict):
    team_id: str
    organization_id: str | None
    metadata: JsonValue
    members_with_roles: list[MemberCase]


class Step(TypedDict):
    function: Literal["disable", "get"]
    team_id: str
    caller: CallerCase
    team: TeamCase | None
    database: bool
    find_failure: Failure | None
    update_failure: Failure | None
    update_missing: bool
    changed_by: str | None
    stored_encrypted: bool
    org_admin: bool


class Input(TypedDict):
    steps: list[Step]


class ErrorOut(TypedDict):
    kind: Literal["detail", "proxy"]
    status: int | None
    detail: JsonValue
    message: str | None
    error_type: str | None
    param: str | None
    code: str | None


class StepResult(TypedDict):
    value: JsonValue
    error: ErrorOut | None
    written: JsonValue
    written_encrypted: bool
    wrote: bool
    refreshed: bool
