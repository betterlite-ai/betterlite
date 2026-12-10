import asyncio
import contextlib
import io
from typing import Final, Literal

from fastapi import HTTPException
from litellm.models.object_permission import LiteLLM_ObjectPermissionTable
from litellm.models.organization import LiteLLM_OrganizationTable
from litellm.models.team import LiteLLM_TeamTable, LiteLLM_TeamTableCachedObj
from litellm.models.verification_token import LiteLLM_VerificationToken
from litellm.proxy import proxy_server
from litellm.proxy._types import LitellmUserRoles, UpdateKeyRequest, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import key_management_endpoints as km
from litellm.proxy.utils import PrismaClient
from litellm.router import Router
from litellm.types.object_permission import ObjectPermissionDict
from pydantic import BaseModel, JsonValue, TypeAdapter
from typing_extensions import TypedDict

class Caller(TypedDict):
    user_id: str | None
    user_role: str | None
    team_id: str | None


class Input(TypedDict):
    entry: Literal["validate", "with_permission"]
    request: dict[str, JsonValue]
    existing: dict[str, JsonValue]
    caller: Caller
    settings: dict[str, JsonValue] | None
    teams: list[dict[str, JsonValue]]
    orgs: list[dict[str, JsonValue]]
    router: bool | None
    database: bool | None
    denies: list[str]
    normalize_mcp: list[str] | None


class Rejection(BaseModel):
    status_code: int
    detail: str | dict[str, str]


class View(TypedDict):
    outcome: str
    status: int | None
    detail: JsonValue
    events: list[str]
    writes: list[str]
    permission: JsonValue


_REJECTION: Final = TypeAdapter(Rejection)
_JSON: Final = TypeAdapter(JsonValue)
_TEAMS: Final = TypeAdapter(list[LiteLLM_TeamTableCachedObj])
_ORGS: Final = TypeAdapter(list[LiteLLM_OrganizationTable])


def text(value: str | None) -> str:
    if value is None:
        return ""
    return value


class Database(PrismaClient):
    def __init__(self) -> None: ...


class FakeRouter(Router):
    def __init__(self) -> None: ...


class Script:
    def __init__(self, data: Input) -> None:
        self.events: list[str] = []
        self.denies = frozenset(data["denies"])
        self.normalize_mcp = data["normalize_mcp"]
        team_rows: list[LiteLLM_TeamTableCachedObj] = _TEAMS.validate_python(data["teams"])
        self.teams = {team_row.team_id: team_row for team_row in team_rows}
        org_rows: list[LiteLLM_OrganizationTable] = _ORGS.validate_python(data["orgs"])
        self.orgs: dict[str, LiteLLM_OrganizationTable] = {}
        for org_row in org_rows:
            if org_row.organization_id is not None:
                self.orgs[org_row.organization_id] = org_row

    def note(self, event: str) -> None:
        self.events.append(event)

    def deny(self, check: str, status: int) -> None:
        if check in self.denies:
            raise HTTPException(status_code=status, detail={"error": f"{check} denied"})

    async def get_team(
        self, *, team_id: str, check_db_only: bool, prisma_client: PrismaClient | None,
        user_api_key_cache: UserApiKeyCache) -> LiteLLM_TeamTableCachedObj | None:
        del prisma_client, user_api_key_cache, check_db_only
        self.note(f"team:{team_id}")
        return self.teams.get(team_id)

    async def get_org(
        self, *, org_id: str, user_api_key_cache: UserApiKeyCache,
        prisma_client: PrismaClient) -> LiteLLM_OrganizationTable | None:
        del user_api_key_cache, prisma_client
        self.note(f"org:{org_id}")
        return self.orgs.get(org_id)

    def common_access(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L814-L831
        self, *, user_api_key_dict: UserAPIKeyAuth, data: UpdateKeyRequest,
        user_id: str | None, llm_router: Router | None, premium_user: bool) -> None:
        del user_api_key_dict, data, llm_router, premium_user
        self.note(f"common_access:{text(user_id)}")
        self.deny("common_access", 403)

    async def key_admin_access(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L7237-L7280
        self, *, user_api_key_dict: UserAPIKeyAuth, prisma_client: PrismaClient | None,
        hashed_token: str | None, user_api_key_cache: UserApiKeyCache, route: str) -> None:
        del user_api_key_dict, prisma_client, user_api_key_cache
        self.note(f"key_admin_access:{route}:{text(hashed_token)}")
        self.deny("key_admin_access", 403)

    async def team_key_limits(
        self, *, team_table: LiteLLM_TeamTableCachedObj, data: UpdateKeyRequest,
        prisma_client: PrismaClient) -> None:
        del data, prisma_client
        self.note(f"team_key_limits:{team_table.team_id}")
        self.deny("team_key_limits", 400)

    async def project_key_limits(
        self, *, project_id: str, data: UpdateKeyRequest, prisma_client: PrismaClient,
        user_api_key_cache: UserApiKeyCache) -> None:
        del data, prisma_client, user_api_key_cache
        self.note(f"project_key_limits:{project_id}")
        self.deny("project_key_limits", 400)

    async def org_key_limits(
        self, *, org_table: LiteLLM_OrganizationTable, data: UpdateKeyRequest,
        prisma_client: PrismaClient) -> None:
        del data, prisma_client
        self.note(f"org_key_limits:{text(org_table.organization_id)}")
        self.deny("org_key_limits", 400)

    async def org_assignment(
        self, *, user_api_key_dict: UserAPIKeyAuth, organization_id: str,
        prisma_client: PrismaClient) -> None:
        del prisma_client
        owner = text(user_api_key_dict.user_id)
        self.note(f"org_assignment:{owner}:{organization_id}")
        self.deny("org_assignment", 403)

    async def end_user_budget(
        self, *, requested_budget_id: str | None, existing_budget_id: str | None,
        user_api_key_dict: UserAPIKeyAuth, prisma_client: PrismaClient) -> None:
        del user_api_key_dict, prisma_client
        requested = text(requested_budget_id)
        existing = text(existing_budget_id)
        self.note(f"end_user_budget:{requested}:{existing}")
        self.deny("end_user_budget", 403)

    async def team_change(
        self, *, key: LiteLLM_VerificationToken, team: LiteLLM_TeamTable,
        change_initiated_by: UserAPIKeyAuth, llm_router: Router) -> None:
        del key, change_initiated_by, llm_router
        self.note(f"team_change:{team.team_id}")
        self.deny("team_change", 400)

    async def mcp_servers(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/object_permission_utils.py#L654-L660
        self, *, object_permission: ObjectPermissionDict | None,
        team_obj: LiteLLM_TeamTableCachedObj | None, prisma_client: PrismaClient | None,
        is_proxy_admin: bool, existing_key_object_permission: LiteLLM_ObjectPermissionTable | None,
    ) -> ObjectPermissionDict | None:
        del prisma_client, is_proxy_admin
        team_id = "" if team_obj is None else team_obj.team_id
        stored: list[str] | None = None
        if existing_key_object_permission is not None:
            stored = existing_key_object_permission.mcp_servers
        count = 0 if stored is None else len(stored)
        self.note(f"mcp_servers:{team_id}:{count}")
        self.deny("mcp_servers", 403)
        if self.normalize_mcp is not None and object_permission is not None:
            object_permission["mcp_servers"] = self.normalize_mcp
        return object_permission

    async def search_tools(
        self, *, object_permission: ObjectPermissionDict | None, is_proxy_admin: bool,
        team_obj: LiteLLM_TeamTableCachedObj | None) -> None:
        del object_permission
        team_id = "" if team_obj is None else team_obj.team_id
        self.note(f"search_tools:{team_id}:{int(is_proxy_admin)}")
        self.deny("search_tools", 403)

    async def vector_stores(
        self, *, object_permission: ObjectPermissionDict | None, is_proxy_admin: bool,
        team_obj: LiteLLM_TeamTableCachedObj | None) -> None:
        del object_permission
        team_id = "" if team_obj is None else team_obj.team_id
        self.note(f"vector_stores:{team_id}:{int(is_proxy_admin)}")
        self.deny("vector_stores", 403)


class Checks:
    script: Script

    def __init__(self, script: Script) -> None:
        self.script = script

    async def can_team_member_execute_key_management_endpoint(  # ast-grep-ignore: no-long-names  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/team_member_permission_checks.py#L57-L63
        self, *, user_api_key_dict: UserAPIKeyAuth, route: str, prisma_client: PrismaClient,
        user_api_key_cache: UserApiKeyCache, existing_key_row: LiteLLM_VerificationToken,
    ) -> None:
        del user_api_key_dict, route, prisma_client, user_api_key_cache
        self.script.note(f"team_route:{text(existing_key_row.team_id)}")
        self.script.deny("team_route", 403)

    def enforce_member_can_assign_access_groups(  # ast-grep-ignore: no-long-names
        self, *, user_api_key_dict: UserAPIKeyAuth, team_table: LiteLLM_TeamTableCachedObj | None,
        access_group_ids: list[str] | None) -> None:
        del user_api_key_dict
        team_id = "" if team_table is None else team_table.team_id
        count = 0 if access_group_ids is None else len(access_group_ids)
        self.script.note(f"access_groups:{team_id}:{count}")
        self.script.deny("access_groups", 403)


def build_auth(caller: Caller) -> UserAPIKeyAuth:
    role = caller["user_role"]
    resolved = None if role is None else LitellmUserRoles(role)
    return UserAPIKeyAuth(user_id=caller["user_id"], user_role=resolved, team_id=caller["team_id"])


def permission_view(request: UpdateKeyRequest) -> JsonValue:
    permission = request.object_permission
    if permission is None:
        return None
    return _JSON.validate_json(permission.model_dump_json(exclude_unset=True))


def allowed(script: Script, request: UpdateKeyRequest) -> View:
    return {
        "outcome": "allowed", "status": None, "detail": None, "events": script.events,
        "writes": [], "permission": permission_view(request),
    }


def rejection(raised: HTTPException, script: Script, request: UpdateKeyRequest) -> View:
    rejected = _REJECTION.validate_python(raised, from_attributes=True)
    return {
        "outcome": "rejected", "status": rejected.status_code,
        "detail": _JSON.validate_python(rejected.detail), "events": script.events,
        "writes": [], "permission": permission_view(request),
    }


def install(data: Input, script: Script) -> None:
    proxy_server.general_settings = {} if data["settings"] is None else data["settings"]
    km.get_team_object = script.get_team  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3241-L3244
    km.get_org_object = script.get_org  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3326-L3330
    km.common_key_access_checks = script.common_access  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3123-L3129
    km._check_key_admin_access = script.key_admin_access  # noqa: SLF001  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3229-L3236
    km._check_team_key_limits = script.team_key_limits  # noqa: SLF001  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3252-L3258
    km._check_project_key_limits = script.project_key_limits  # noqa: SLF001  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3264-L3272
    km._check_org_key_limits = script.org_key_limits  # noqa: SLF001  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3334-L3343
    km._validate_caller_can_assign_key_org = script.org_assignment  # noqa: SLF001  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3313-L3321
    km._validate_end_user_budget_id_change = script.end_user_budget  # noqa: SLF001  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3187-L3193
    km.validate_key_team_change = script.team_change  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3346-L3352
    km.TeamMemberPermissionChecks = Checks(script)  # type: ignore[assignment, misc]  # pyright: ignore[reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3131-L3137
    km.validate_key_mcp_servers_against_team = script.mcp_servers  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3349-L3352
    km.validate_key_search_tools_against_team = script.search_tools  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L2961-L2965
    km.validate_key_vector_stores_against_team = script.vector_stores  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L2966-L2970


async def execute(data: Input, script: Script) -> View:
    request = UpdateKeyRequest.model_validate(data["request"])  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L1441
    existing = LiteLLM_VerificationToken.model_validate(data["existing"])  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/verification_token.py#L16
    auth = build_auth(data["caller"])
    cache = UserApiKeyCache()
    client = None if data["database"] is False else Database()
    router = None if data["router"] is False else FakeRouter()
    updated = request
    try:
        if data["entry"] == "validate":
            await km._validate_update_key_data(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L3064-L3352
                data=request, existing_key_row=existing, user_api_key_dict=auth, llm_router=router,
                premium_user=False, prisma_client=client, user_api_key_cache=cache)
        else:
            updated = await km._with_validated_object_permission(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L2914-L2936
                update_key_request=request, team_obj=None, existing_key_row=existing,
                prisma_client=client, user_api_key_cache=cache, user_api_key_dict=auth)
    except HTTPException as raised:
        return rejection(raised, script, request)
    return allowed(script, updated)


def run(input_value: Input) -> JsonValue:
    with contextlib.redirect_stdout(io.StringIO()):
        script = Script(input_value)
        install(input_value, script)
        return _JSON.validate_python(asyncio.run(execute(input_value, script)))
