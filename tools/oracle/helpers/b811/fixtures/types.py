from typing import Final, NotRequired, TypedDict

from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import LiteLLM_UserTable, LiteLLM_VerificationToken, UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"


class CallerSpec(TypedDict):
    user_id: str | None
    user_role: str | None
    api_key: str | None
    team_id: str | None
    metadata: JsonValue
    team_metadata: JsonValue
    org_admin: bool


class Spec(TypedDict):
    team_ids: list[str]
    teams: list[dict[str, JsonValue]]
    audit_teams: list[dict[str, JsonValue]]
    keys: list[dict[str, JsonValue]]
    jwt_cache_keys: list[str]
    users: list[dict[str, JsonValue]]
    memberships: list[dict[str, JsonValue]]
    audit_enabled: bool
    fail_at: str | None
    caller: CallerSpec
    litellm_changed_by: str | None


class MembershipSpec(TypedDict):
    user_id: str
    team_id: str


class TeamIdWhere(TypedDict):
    team_id: str


TeamIn = TypedDict("TeamIn", {"in": list[str]})


class TeamInWhere(TypedDict):
    team_id: TeamIn


UserEmailIn = TypedDict("UserEmailIn", {"in": list[str], "mode": NotRequired[str]})


class EmailWhere(TypedDict):
    user_email: UserEmailIn


class AuditData(TypedDict):
    object_id: str
    changed_by: str | None
    changed_by_api_key: str | None
    before_value: JsonValue
    updated_values: JsonValue


class AuditRecord(TypedDict):
    object_id: str
    changed_by: str | None
    changed_by_api_key: str | None
    before_value: JsonValue
    updated_values: JsonValue


class UserState(TypedDict):
    user_id: str
    teams: list[str]


class MembershipState(TypedDict):
    user_id: str
    team_id: str


class DeleteTeamResult(TypedDict):
    deleted_teams: list[str]


class Outcome(TypedDict):
    status: int
    error: str
    deleted_teams: list[str]
    events: list[str]
    archives: list[JsonValue]
    audits: list[JsonValue]
    key_archives: list[str]
    key_audits: list[str]
    users: list[UserState]
    memberships: list[MembershipState]
    teams: list[str]
    deleted: list[str]
    metrics: list[str]


JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
SPEC: Final[TypeAdapter[Spec]] = TypeAdapter(Spec)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
TOKEN: Final[TypeAdapter[LiteLLM_VerificationToken]] = TypeAdapter(LiteLLM_VerificationToken)
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
AUTH: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
TEXT_OR_NONE: Final[TypeAdapter[str | None]] = TypeAdapter(str | None)
MEMBERSHIP: Final[TypeAdapter[MembershipSpec]] = TypeAdapter(MembershipSpec)
TEAM_ID_WHERE: Final[TypeAdapter[TeamIdWhere]] = TypeAdapter(TeamIdWhere)
TEAM_IN_WHERE: Final[TypeAdapter[TeamInWhere]] = TypeAdapter(TeamInWhere)
EMAIL_WHERE: Final[TypeAdapter[EmailWhere]] = TypeAdapter(EmailWhere)
DELETE_RESULT: Final[TypeAdapter[DeleteTeamResult]] = TypeAdapter(DeleteTeamResult)
AUDIT_DATA: Final[TypeAdapter[AuditData]] = TypeAdapter(AuditData)
