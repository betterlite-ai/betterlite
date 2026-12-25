import asyncio
from typing import Final, Literal, Self, TypeAlias, TypedDict

import litellm
from fastapi import HTTPException
from litellm.models.team import LiteLLM_TeamTable
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy._types import (
    LiteLLM_TeamMembership,
    NewUserRequest,
    ProxyErrorTypes,
    ProxyException,
    TeamMemberAddRequest,
    UserAPIKeyAuth,
)
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management.users.service import holds_org_admin
from litellm.proxy.management_endpoints import internal_user_endpoints, team_endpoints
from litellm.proxy.management_endpoints.internal_user_endpoints import (
    _add_user_to_team,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L354-L410
    _check_duplicate_user_email,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L294-L304
    _check_duplicate_user_id,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L307-L316
    _fetch_user_team_ids,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L470-L472
    _hash_password_in_dict,  # pyright: ignore[reportPrivateUsage, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L184-L203
    _strip_password_from_response,  # pyright: ignore[reportPrivateUsage, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L206-L213
    _update_internal_new_user_params,  # pyright: ignore[reportPrivateUsage, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L216-L249
    get_team_from_list,
)
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter

_JSON: Final = TypeAdapter(JsonValue)


class PasswordCall(TypedDict):
    function: Literal["password"]
    data: dict[str, JsonValue]
    prevalidated: bool


class StripCall(TypedDict):
    function: Literal["strip_password"]
    response: JsonValue


class NewUserCall(TypedDict):
    function: Literal["new_user"]
    data: dict[str, JsonValue]
    user_role: str | None
    defaults: dict[str, JsonValue] | None
    max_budget: float | None
    budget_duration: str | None


class DuplicateCall(TypedDict):
    function: Literal["duplicate"]
    field: Literal["email", "id"]
    value: str | None
    stored: str | None
    connected: bool


class TeamAddCall(TypedDict):
    function: Literal["team_add"]
    user_id: str
    caller: str
    team_id: str
    failure: Literal[
        "success",
        "http_known",
        "http_other",
        "proxy_duplicate",
        "other_substring",
        "unexpected",
    ]


class FetchTeamsCall(TypedDict):
    function: Literal["fetch_teams"]
    user_id: str
    teams: list[str] | None


class TeamFromListCall(TypedDict):
    function: Literal["team_from_list"]
    teams: list[dict[str, JsonValue]] | None
    team_id: str


class OrgAdminCall(TypedDict):
    function: Literal["org_admin"]
    user: dict[str, JsonValue] | None
    organization_id: str


Call: TypeAlias = (
    PasswordCall
    | StripCall
    | NewUserCall
    | DuplicateCall
    | TeamAddCall
    | FetchTeamsCall
    | TeamFromListCall
    | OrgAdminCall
)


class Input(TypedDict):
    calls: list[Call]


class _Row:
    def __init__(self, value: str, *, email: bool) -> None:
        self.user_email = value if email else None
        self.user_id = None if email else value


class _Rows:
    def __init__(self, stored: str | None, field: str, teams: list[str] | None) -> None:
        self.stored = stored
        self.field = field
        self.teams = teams
        self.queries: list[dict[str, dict[str, str]]] = []

    async def find_first(self, *, where: dict[str, dict[str, str]]) -> _Row | None:
        self.queries.append(where)
        if self.stored is None:
            return None
        return _Row(self.stored, email=self.field == "user_email")

    async def find_unique(self, *, where: dict[str, str]) -> Self | None:
        if not where or self.teams is None:
            return None
        return self


class _Wrapper(PrismaWrapper):
    def __init__(self, table: _Rows) -> None:
        self.litellm_usertable = table


class _Client(PrismaClient):
    def __init__(self, wrapper: _Wrapper) -> None:
        self.db = wrapper


class _TeamAdder:
    def __init__(self, failure: str) -> None:
        self.failure = failure
        self.caller: str | None = None
        self.requests: list[JsonValue] = []

    async def __call__(
        self, *, data: TeamMemberAddRequest, user_api_key_dict: UserAPIKeyAuth
    ) -> None:
        self.caller = user_api_key_dict.user_id
        self.requests.append(_JSON.validate_json(data.model_dump_json()))
        if self.failure == "http_known":
            raise HTTPException(status_code=400, detail="Member already exists in team")
        if self.failure == "http_other":
            raise HTTPException(status_code=400, detail="the budget is invalid")
        if self.failure == "proxy_duplicate":
            raise ProxyException(
                message="duplicate member",
                type=ProxyErrorTypes.team_member_already_in_team,
                param=None,
            )
        if self.failure == "other_substring":
            raise ValueError("the member doesn't exist")
        if self.failure == "unexpected":
            raise ValueError("unexpected failure")


class _Hasher:
    def __call__(self, _password: str) -> str:
        return "<hashed>"


def _recorded_query(table: _Rows) -> JsonValue:
    if not table.queries:
        return None
    clause = table.queries[0][table.field]
    return {
        "field": table.field,
        "value": clause["equals"],
        "insensitive": "mode" in clause,
    }


def _password_outcome(call: PasswordCall) -> JsonValue:
    data: dict[str, JsonValue] = dict(call["data"])
    internal_user_endpoints.hash_password = _Hasher()  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L7128-L7137
    try:
        asyncio.run(_hash_password_in_dict(data, {}, password_prevalidated=call["prevalidated"]))
    except (HTTPException, ProxyException):  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L184-L203
        return {"ok": False}
    return {"ok": True, "data": _JSON.validate_python(data)}


def _strip_outcome(call: StripCall) -> JsonValue:
    response = call["response"]
    _strip_password_from_response(response)
    return _JSON.validate_python(response)


def _new_user_outcome(call: NewUserCall) -> JsonValue:
    litellm.default_internal_user_params = call["defaults"]
    litellm.max_internal_user_budget = call["max_budget"]
    litellm.internal_user_budget_duration = call["budget_duration"]
    request = NewUserRequest.model_validate({"user_role": call["user_role"]})  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L1939-L1967
    data: dict[str, JsonValue] = dict(call["data"])
    _update_internal_new_user_params(data, request)
    if "user_id" in call["data"] and call["data"]["user_id"] is None:
        data["user_id"] = "<generated>"
    return {"data": _JSON.validate_python(data)}


def _duplicate_outcome(call: DuplicateCall) -> JsonValue:
    field = "user_email" if call["field"] == "email" else "user_id"
    table = _Rows(call["stored"], field, None)
    client: PrismaClient | None = None
    if call["connected"]:
        client = _Client(_Wrapper(table))
    try:
        if call["field"] == "email":
            asyncio.run(_check_duplicate_user_email(call["value"], client))
        else:
            asyncio.run(_check_duplicate_user_id(call["value"], client))
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L287-L291
        return {
            "status": error.status_code,
            "detail": error.detail,
            "where": _recorded_query(table),
        }
    except Exception as error:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L269-L270
        return {"exception": str(error), "where": _recorded_query(table)}
    return {"ok": True, "where": _recorded_query(table)}


def _team_add_outcome(call: TeamAddCall) -> JsonValue:
    adder = _TeamAdder(call["failure"])
    team_endpoints.team_member_add = adder  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3356-L3420
    caller = UserAPIKeyAuth(user_id=call["caller"])
    raised = False
    try:
        asyncio.run(
            _add_user_to_team(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L354-L410
                user_id=call["user_id"], team_id=call["team_id"], user_api_key_dict=caller
            )
        )
    except ValueError:
        raised = True
    request = adder.requests[0] if adder.requests else None
    return {"request": request, "raised": raised}


def _fetch_teams_outcome(call: FetchTeamsCall) -> JsonValue:
    table = _Rows(None, "", call["teams"])
    teams = asyncio.run(_fetch_user_team_ids(call["user_id"], _Client(_Wrapper(table))))
    return _JSON.validate_python(list(teams))  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L470-L472


def _team_from_list_outcome(call: TeamFromListCall) -> JsonValue:
    teams: list[LiteLLM_TeamTable] | None = None
    if call["teams"] is not None:
        teams = [LiteLLM_TeamTable.model_validate(team) for team in call["teams"]]  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L710-L720
    match get_team_from_list(teams, call["team_id"]):
        case LiteLLM_TeamTable() as found:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L710-L720
            return _JSON.validate_python(found.team_alias)
        case LiteLLM_TeamMembership() | None:
            return None


def _org_admin_outcome(call: OrgAdminCall) -> JsonValue:
    user = None if call["user"] is None else LiteLLM_UserTable.model_validate(call["user"])  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management/users/service.py#L13-L17
    return {"holds": holds_org_admin(user, call["organization_id"])}


def _outcome(call: Call) -> JsonValue:  # noqa: PLR0911  # one branch per operation, mirroring https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L184-L472
    if call["function"] == "password":
        return _password_outcome(call)
    if call["function"] == "strip_password":
        return _strip_outcome(call)
    if call["function"] == "new_user":
        return _new_user_outcome(call)
    if call["function"] == "duplicate":
        return _duplicate_outcome(call)
    if call["function"] == "team_add":
        return _team_add_outcome(call)
    if call["function"] == "fetch_teams":
        return _fetch_teams_outcome(call)
    if call["function"] == "team_from_list":
        return _team_from_list_outcome(call)
    return _org_admin_outcome(call)


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    parsed = TypeAdapter(Input).validate_python(input_value)
    return _JSON.validate_python([_outcome(call) for call in parsed["calls"]])  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L184-L472
