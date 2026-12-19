import asyncio
from typing import Literal, Protocol, TypedDict

from litellm.models.object_permission import LiteLLM_ObjectPermissionTable
from litellm.models.team import LiteLLM_TeamTableCachedObj, Member
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy import proxy_server
from litellm.proxy._experimental.mcp_server.auth.user_api_key_auth_mcp import MCPRequestHandler
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.utils import PrismaClient
from pydantic import BaseModel, TypeAdapter


class OwnCall(TypedDict):
    function: Literal["source_own"]
    fresh: bool
    explicit: bool


class TeamCall(TypedDict):
    function: Literal["source_team"]


class Grant(TypedDict):
    team_id: str | None
    org_id: str | None
    servers: list[str]


class Attribution(TypedDict):
    function: Literal["attribution"]
    sources: list[Grant]
    server: str


class Permission(TypedDict):
    mcp_servers: list[str] | None


class Wire(TypedDict):
    user_id: str | None
    team_id: str | None
    org_id: str | None
    object_permission_id: str | None
    object_permission: Permission | None
    access_group_ids: list[str] | None
    api_key: str | None
    token: str | None
    user_role: str | None
    rpm_limit: int | None


class SourceAnswer(TypedDict):
    identity: Wire
    fresh: bool
    explicit: bool
    admitted: bool


class Choice(TypedDict):
    team_id: str | None
    org_id: str | None


class CacheSeed(Protocol):
    def set_cache(self, key: str, value: BaseModel) -> None: ...


class StubClient(PrismaClient):
    def __init__(self) -> None:
        pass


def run(value: OwnCall | TeamCall | Attribution) -> SourceAnswer | Choice | None:
    if value["function"] == "attribution":
        return asyncio.run(attribution(value))
    client = proxy_server.prisma_client
    previous_cache = proxy_server.user_api_key_cache
    cache = UserApiKeyCache()
    proxy_server.prisma_client = None
    proxy_server.user_api_key_cache = cache
    try:
        if value["function"] == "source_team":
            proxy_server.prisma_client = StubClient()
            seed_team(cache)
        return asyncio.run(source(value))
    finally:
        proxy_server.prisma_client = client
        proxy_server.user_api_key_cache = previous_cache


def seed_team(cache: CacheSeed) -> None:
    cache.set_cache("human", LiteLLM_UserTable(user_id="human", teams=["team"]))
    cache.set_cache(
        "team_id:team",
        LiteLLM_TeamTableCachedObj(
            team_id="team", members_with_roles=[Member(user_id="human", role="user")]
        ),
    )


async def source(value: OwnCall | TeamCall) -> SourceAnswer:
    original = UserAPIKeyAuth(
        user_id="human",
        api_key="sk-secret",
        user_role=LitellmUserRoles.PROXY_ADMIN,
        rpm_limit=12,
        object_permission_id="own",
        access_group_ids=["group"],
        object_permission=LiteLLM_ObjectPermissionTable(
            object_permission_id="own", mcp_servers=["server"]
        ),
    )
    if value["function"] == "source_own":
        original.requires_fresh_policy = value["fresh"]
        original.mcp_explicit_grants_only = value["explicit"]
    original.mcp_admitted_user_subject = True
    sources = await MCPRequestHandler.admitted_subject_sources(original)
    chosen = sources.pop()
    return SourceAnswer(
        identity=TypeAdapter(Wire).validate_json(chosen.model_dump_json()),
        fresh=chosen.requires_fresh_policy,
        explicit=chosen.mcp_explicit_grants_only,
        admitted=chosen.mcp_admitted_user_subject,
    )


async def attribution(value: Attribution) -> Choice | None:
    grants = [
        (UserAPIKeyAuth(team_id=grant["team_id"], org_id=grant["org_id"]), set(grant["servers"]))
        for grant in value["sources"]
    ]
    chosen = await MCPRequestHandler.attributing_source_for_server(
        UserAPIKeyAuth(), value["server"], grants
    )
    if chosen is None:
        return None
    return TypeAdapter(Choice).validate_json(chosen.model_dump_json())
