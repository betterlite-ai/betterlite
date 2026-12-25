import asyncio
from typing import Final, Literal, NotRequired, TypedDict

from litellm.models.team import LiteLLM_TeamTableCachedObj
from litellm.proxy import proxy_server
from litellm.proxy._types import (
    LitellmUserRoles,
    TeamModelAddRequest,
    TeamModelDeleteRequest,
    UserAPIKeyAuth,
)
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management.teams.access import TeamAccess
from litellm.proxy.management_endpoints import team_endpoints
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from starlette.requests import Request
from starlette.types import Scope

ALL_PROXY_MODELS: Final = "all-proxy-models"


class TeamInput(TypedDict):
    team_id: str
    models: NotRequired[list[str] | None]
    organization_id: NotRequired[str | None]
    team_admin: NotRequired[str | None]
    litellm_model_table: NotRequired[bool]
    object_permission: NotRequired[bool]


class RequestInput(TypedDict):
    team_id: str
    models: list[str]


class CallerInput(TypedDict):
    user_id: NotRequired[str | None]
    user_role: NotRequired[str | None]
    org_admin: NotRequired[bool]


class MutationCall(TypedDict):
    function: Literal["team_model_add", "team_model_delete"]
    has_database: bool
    request: RequestInput
    caller: CallerInput
    team: NotRequired[TeamInput | None]


class Input(TypedDict):
    calls: list[JsonValue]


JSON: Final = TypeAdapter(JsonValue)
MUTATION_CALL: Final = TypeAdapter(MutationCall)
MODELS: Final = TypeAdapter(list[str])


class FakeRow:
    table: "FakeTeamTable"

    def __init__(self, table: "FakeTeamTable") -> None:
        self.table = table

    @property
    def team_id(self) -> str:
        team = self.table.team
        if team is None:
            raise LookupError("the team row is absent")
        return team["team_id"]

    def model_dump(self) -> JsonValue:
        team = self.table.team
        if team is None:
            raise LookupError("the team row is absent")
        admin = team.get("team_admin")
        members: list[JsonValue] = (
            [] if admin is None else [{"user_id": admin, "role": "admin"}]
        )
        models = self.table.models
        model_table: JsonValue = (
            {"id": 7, "created_by": "creator", "updated_by": "editor"}
            if team.get("litellm_model_table")
            else None
        )
        permission: JsonValue = (
            {"object_permission_id": "op-1"} if team.get("object_permission") else None
        )
        row: dict[str, JsonValue] = {
            "team_id": team["team_id"],
            "team_alias": None,
            "organization_id": team.get("organization_id"),
            "admins": [],
            "members": [],
            "members_with_roles": members,
            "models": [] if models is None else list[JsonValue](models),
            "litellm_model_table": model_table,
            "object_permission": permission,
        }
        return JSON.validate_python(row)


class FakeTeamTable:
    team: TeamInput | None
    models: list[str] | None

    def __init__(self, team: TeamInput | None) -> None:
        self.team = team
        self.models = None if team is None else team.get("models")

    def append(self, team_id: str, models: list[str]) -> None:
        team = self.team
        if team is None or team["team_id"] != team_id:
            return
        current = self.models
        base = list(current) if current else [ALL_PROXY_MODELS]
        merged: list[str] = []
        for model in [*base, *models]:
            if model not in merged:
                merged.append(model)
        self.models = merged

    async def find_unique(self, *, where: dict[str, str]) -> FakeRow | None:
        team = self.team
        if team is None or team["team_id"] != where["team_id"]:
            return None
        return FakeRow(self)

    async def update(
        self,
        *,
        where: dict[str, str],
        data: dict[str, JsonValue],
        include: dict[str, bool],
    ) -> FakeRow | None:
        del include
        team = self.team
        if team is None or team["team_id"] != where["team_id"]:
            return None
        if "models" in data:
            self.models = MODELS.validate_python(data["models"])
        return FakeRow(self)


class FakeDatabase(PrismaWrapper):
    def __init__(self, teams: FakeTeamTable) -> None:
        self.litellm_teamtable = teams

    async def execute_raw(self, query: str, models: list[str], team_id: str) -> int:
        del query
        self.litellm_teamtable.append(team_id, models)
        return 1


class FakePrismaClient(PrismaClient):
    def __init__(self, database: FakeDatabase) -> None:
        self.db = database


class FakeOrgRoles:
    admin_user: str | None

    def __init__(self, caller: CallerInput) -> None:
        self.admin_user = caller.get("user_id") if caller.get("org_admin") else None

    async def is_org_admin(self, user_id: str, organization_id: str) -> bool:
        if not organization_id:
            return False
        return self.admin_user == user_id


class FixedAccess:
    access: TeamAccess

    def __init__(self, access: TeamAccess) -> None:
        self.access = access

    def __call__(self) -> TeamAccess:
        return self.access


def user_auth(caller: CallerInput) -> UserAPIKeyAuth:
    role_text = caller.get("user_role")
    role = None if role_text is None else LitellmUserRoles(role_text)
    return UserAPIKeyAuth(user_id=caller.get("user_id"), user_role=role)


def cache_state(cache: UserApiKeyCache, team_id: str) -> JsonValue:
    cached = cache.get_cache(
        key=f"team_id:{team_id}",
        model_type=LiteLLM_TeamTableCachedObj,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L104-L127
    )
    if cached is None:
        return None
    state: dict[str, JsonValue] = {
        "team_id": cached.team_id,
        "models": list[JsonValue](cached.models),
        "litellm_model_table": cached.litellm_model_table is not None,
        "object_permission": cached.object_permission is not None,
    }
    return state


def mutation_answer(call: MutationCall, *, delete: bool) -> JsonValue:
    table = FakeTeamTable(call.get("team"))
    cache = UserApiKeyCache()
    proxy_server.user_api_key_cache = cache
    database = FakePrismaClient(FakeDatabase(table)) if call["has_database"] else None
    proxy_server.prisma_client = database
    access = TeamAccess(org_roles=FakeOrgRoles(call["caller"]))
    team_endpoints.get_team_access = FixedAccess(access)  # type: ignore[attr-defined]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType, reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management/teams/dependencies.py#L7-L9
    request = call["request"]
    caller = user_auth(call["caller"])
    headers: list[tuple[bytes, bytes]] = []
    scope: Scope = {
        "type": "http",
        "method": "POST",
        "path": "/team/model/add",
        "headers": headers,
        "query_string": b"",
    }
    http_request = Request(scope)
    ok: bool
    status: int | None
    error: JsonValue
    try:
        if delete:
            asyncio.run(team_endpoints.team_model_delete(  # type: ignore[misc]  # pyright: ignore[reportAny, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L6173-L6247
                data=TeamModelDeleteRequest(
                    team_id=request["team_id"], models=request["models"]
                ),
                http_request=http_request,
                user_api_key_dict=caller,
            ))
        else:
            asyncio.run(team_endpoints.team_model_add(  # type: ignore[misc]  # pyright: ignore[reportAny, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L6057-L6112
                data=TeamModelAddRequest(
                    team_id=request["team_id"], models=request["models"]
                ),
                http_request=http_request,
                user_api_key_dict=caller,
            ))
        ok = True
        status = 200
        error = None
    except HTTPException as exception:
        ok = False
        status = exception.status_code
        error = JSON.validate_python(exception.detail)
    outcome: dict[str, JsonValue] = {
        "ok": ok,
        "status": status,
        "error": error,
        "cache": cache_state(cache, request["team_id"]),
    }
    return JSON.validate_python(outcome)


def answer(call: JsonValue) -> JsonValue:
    mutation = MUTATION_CALL.validate_python(call)
    return mutation_answer(mutation, delete=mutation["function"] == "team_model_delete")


def run(input_value: Input) -> JsonValue:
    answers: list[JsonValue] = [answer(call) for call in input_value["calls"]]
    payload: dict[str, JsonValue] = {"calls": answers}
    return JSON.validate_python(payload)
