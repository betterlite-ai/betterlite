import sys
from types import ModuleType
from typing import Final, TypedDict

from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.caching.dual_cache import DualCache
from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints.team_endpoints import router
from pydantic import JsonValue, TypeAdapter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
INFO_PATH: Final = "/team/info"


class GroupFields(TypedDict):
    access_group_id: str
    access_group_name: str
    access_model_names: list[str]
    access_mcp_server_ids: list[str]
    access_agent_ids: list[str]


class TeamFields(TypedDict, total=False):
    team_id: str


class Input(TypedDict):
    team: TeamFields
    groups: list[GroupFields]


class GrantFields(TypedDict):
    access_group_id: str
    access_group_name: str
    models: list[str]
    mcp_server_ids: list[str]
    agent_ids: list[str]


class TeamInfoFields(TypedDict):
    access_group_models: list[str]
    access_group_mcp_server_ids: list[str]
    access_group_agent_ids: list[str]
    access_group_details: list[GrantFields]


class Answer(TypedDict):
    team_info: TeamInfoFields


class Output(TypedDict):
    access_group_models: list[str]
    access_group_mcp_server_ids: list[str]
    access_group_agent_ids: list[str]
    access_group_details: list[GrantFields]


ANSWER: Final = TypeAdapter(Answer)


class Group:
    def __init__(self, fields: GroupFields) -> None:
        self.access_group_id = fields["access_group_id"]
        self.access_group_name = fields["access_group_name"]
        self.access_model_names = fields["access_model_names"]
        self.access_mcp_server_ids = fields["access_mcp_server_ids"]
        self.access_agent_ids = fields["access_agent_ids"]


class TeamTable:
    def __init__(self, team: LiteLLM_TeamTable) -> None:
        self.team = team

    async def find_unique(self, **_options: JsonValue) -> LiteLLM_TeamTable:
        del _options
        return self.team


class MembershipTable:
    async def find_many(self, **_options: JsonValue) -> list[JsonValue]:
        del _options
        return []


class GroupTable:
    def __init__(self, groups: list[Group]) -> None:
        self.groups = groups

    async def find_many(self, **_options: JsonValue) -> list[Group]:
        del _options
        return self.groups


class Prisma:
    def __init__(self, team: LiteLLM_TeamTable, groups: list[Group]) -> None:
        self.db: Prisma = self
        self.litellm_teamtable = TeamTable(team)
        self.litellm_teammembership = MembershipTable()
        self.litellm_accessgrouptable = GroupTable(groups)

    async def get_data(self, **_options: JsonValue) -> list[JsonValue]:
        del _options
        return []


class Limiter:
    def __init__(self) -> None:
        self.dual_cache = DualCache()


class ProxyServer(ModuleType):
    prisma_client: Prisma | None = None
    model_max_budget_limiter: Limiter | None = None
    general_settings: dict[str, JsonValue]
    proxy_logging_obj: ModuleType | None = None
    user_api_key_cache: UserApiKeyCache | None = None


# the team info route with an admin in place of the key check
class App(FastAPI):
    def __init__(self) -> None:
        super().__init__()
        self.dependency_overrides[user_api_key_auth] = self.auth
        self.include_router(router)

    def auth(self) -> UserAPIKeyAuth:
        return UserAPIKeyAuth(user_id="oracle-admin", user_role=LitellmUserRoles.PROXY_ADMIN)


def install_proxy(team: LiteLLM_TeamTable, groups: list[Group]) -> ModuleType | None:
    module = ProxyServer(PROXY_MODULE)
    module.prisma_client = Prisma(team, groups)
    module.model_max_budget_limiter = Limiter()
    module.general_settings = {}
    module.user_api_key_cache = UserApiKeyCache()
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = module
    return saved


def restore_proxy(saved: ModuleType | None) -> None:
    if saved is None:
        del sys.modules[PROXY_MODULE]
        return
    sys.modules[PROXY_MODULE] = saved


APP: Final = App()


def run(input_value: Input) -> Output:
    team = LiteLLM_TeamTable.model_validate(input_value["team"])
    groups = [Group(fields) for fields in input_value["groups"]]
    saved = install_proxy(team, groups)
    try:
        client = TestClient(APP, raise_server_exceptions=False)
        response = client.get(INFO_PATH, params={"team_id": team.team_id})
    finally:
        restore_proxy(saved)
    info = ANSWER.validate_json(response.content)["team_info"]
    # LiteLLM builds the three unions from Python sets, whose order changes from run to run
    return {
        "access_group_models": sorted(info["access_group_models"]),
        "access_group_mcp_server_ids": sorted(info["access_group_mcp_server_ids"]),
        "access_group_agent_ids": sorted(info["access_group_agent_ids"]),
        "access_group_details": info["access_group_details"],
    }
