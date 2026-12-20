import asyncio
import json
import sys
from abc import ABC, abstractmethod
from collections.abc import Awaitable, Callable
from datetime import UTC, datetime
from types import ModuleType
from typing import Final, Literal, NotRequired, TypeAlias, TypedDict, TypeVar, overload

import httpx
from fastapi import FastAPI, Request
from litellm.models.organization_membership import LiteLLM_OrganizationMembershipTable
from litellm.models.team import LiteLLM_TeamTable
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints import internal_user_endpoints
from litellm.proxy.ui_crud_endpoints.proxy_setting_endpoints import UI_SETTINGS_CACHE_KEY
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
JSON: Final = TypeAdapter(JsonValue)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
CREATED: Final = datetime(2024, 1, 1, tzinfo=UTC)
AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")
RoleName: TypeAlias = Literal["proxy_admin", "proxy_admin_viewer"]


class Caller(TypedDict, total=False):
    user_id: str | None
    team_id: str | None
    role: RoleName | None


class Membership(TypedDict):
    organization_id: str


class Row(TypedDict):
    user_id: str
    user_email: str | None


class Params(TypedDict):
    user_id: NotRequired[str | None]
    user_email: NotRequired[str | None]
    search: NotRequired[str | None]
    team_id: NotRequired[str | None]
    page: int
    page_size: int


class Step(TypedDict):
    caller: Caller
    settings: dict[str, JsonValue]
    memberships: list[Membership]
    user_missing: NotRequired[bool]
    teams: list[dict[str, JsonValue]]
    rows: list[Row]
    params: Params


class Input(TypedDict):
    steps: list[Step]


class CacheApi(ABC):
    @abstractmethod
    async def async_get_cache(self, key: str, **_kwargs: JsonValue) -> JsonValue:
        raise NotImplementedError(key)


class FakeCache(CacheApi):
    def __init__(self, settings: dict[str, JsonValue]) -> None:
        self.entries: dict[str, JsonValue] = {UI_SETTINGS_CACHE_KEY: settings}

    @override
    async def async_get_cache(self, key: str, **_kwargs: JsonValue) -> JsonValue:
        return self.entries.get(key)

    async def async_set_cache(
        self, key: str | None, value: JsonValue, **_kwargs: JsonValue
    ) -> None:
        if key is not None:
            self.entries[key] = value


class FakeUserTable:
    def __init__(self, step: Step) -> None:
        caller_id = step["caller"].get("user_id")
        user = None
        if caller_id is not None and step.get("user_missing") is not True:
            memberships = [
                LiteLLM_OrganizationMembershipTable(
                    user_id=caller_id,
                    organization_id=membership["organization_id"],
                    created_at=CREATED,
                    updated_at=CREATED,
                )
                for membership in step["memberships"]
            ]
            user = LiteLLM_UserTable(user_id=caller_id, organization_memberships=memberships)
        self.user: LiteLLM_UserTable | None = user
        self.rows = [
            LiteLLM_UserTable(user_id=row["user_id"], user_email=row["user_email"])
            for row in step["rows"]
        ]
        self.query: dict[str, JsonValue] | None = None

    async def find_unique(
        self, *, where: dict[str, str], **_kwargs: JsonValue
    ) -> LiteLLM_UserTable | None:
        user = self.user
        if user is None or user.user_id != where["user_id"]:
            return None
        return user

    async def find_many(
        self,
        *,
        where: dict[str, JsonValue],
        skip: int,
        take: int,
        order: dict[str, str],
        **_kwargs: JsonValue,
    ) -> list[LiteLLM_UserTable]:
        record: dict[str, JsonValue] = {
            "where": JSON.validate_json(json.dumps(where)),
            "skip": skip,
            "take": take,
            "order": JSON.validate_json(json.dumps(order)),
        }
        self.query = record
        return self.rows


class FakeTeamTable:
    def __init__(self, teams: list[dict[str, JsonValue]]) -> None:
        self.teams: list[LiteLLM_TeamTable] = [TEAM.validate_python(team) for team in teams]

    async def find_unique(
        self, *, where: dict[str, str], **_kwargs: JsonValue
    ) -> LiteLLM_TeamTable | None:
        for team in self.teams:
            if team.team_id == where["team_id"]:
                return team
        return None


class FakeDb:
    def __init__(self, users: FakeUserTable, teams: FakeTeamTable) -> None:
        self.litellm_usertable = users
        self.litellm_teamtable = teams


class FakePrisma:
    db: FakeDb
    writer_db: FakeDb

    def __init__(self, users: FakeUserTable, teams: FakeTeamTable) -> None:
        self.db = FakeDb(users, teams)
        self.writer_db = self.db


class Overrides(dict[AuthCheck, AuthAnswer]):
    def __init__(self, answer: AuthAnswer) -> None:
        super().__init__()
        self.answer = answer

    def __bool__(self) -> bool:
        return True

    @overload
    def get(self, key: AuthCheck, default: None = None, /) -> AuthAnswer | None: ...

    @overload
    def get(self, key: AuthCheck, default: AuthAnswer, /) -> AuthAnswer: ...

    @overload
    def get(self, key: AuthCheck, default: _Default, /) -> AuthAnswer | _Default: ...

    @override
    def get(self, key: AuthCheck, default: _Default | None = None, /) -> AuthAnswer | _Default:
        del key, default
        return self.answer


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self) -> None:
        super().__init__()
        self.caller = UserAPIKeyAuth()
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(internal_user_endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


class FakeServiceLogger:
    async def async_service_success_hook(self, **_kwargs: JsonValue) -> None: ...

    async def async_service_failure_hook(self, **_kwargs: JsonValue) -> None: ...


class FakeInternalUsageCache:
    dual_cache: None

    def __init__(self) -> None:
        self.dual_cache = None


class FakeProxyLogging:
    service_logging_obj: FakeServiceLogger
    internal_usage_cache: FakeInternalUsageCache

    def __init__(self) -> None:
        self.service_logging_obj = FakeServiceLogger()
        self.internal_usage_cache = FakeInternalUsageCache()


class ProxyServer(ModuleType):
    prisma_client: FakePrisma | None = None
    proxy_logging_obj: FakeProxyLogging | None = None
    user_api_key_cache: FakeCache | None = None


def query_params(params: Params) -> dict[str, str | int]:
    query: dict[str, str | int] = {}
    user_id = params.get("user_id")
    if user_id is not None:
        query["user_id"] = user_id
    user_email = params.get("user_email")
    if user_email is not None:
        query["user_email"] = user_email
    search = params.get("search")
    if search is not None:
        query["search"] = search
    team_id = params.get("team_id")
    if team_id is not None:
        query["team_id"] = team_id
    query["page"] = params["page"]
    query["page_size"] = params["page_size"]
    return query


class World:
    def __init__(self, app: App, module: ProxyServer, client: httpx.AsyncClient) -> None:
        self.app = app
        self.module = module
        self.client = client

    async def step(self, step: Step) -> JsonValue:
        users = FakeUserTable(step)
        teams = FakeTeamTable(step["teams"])
        self.module.prisma_client = FakePrisma(users, teams)
        self.module.user_api_key_cache = FakeCache(step["settings"])
        caller = step["caller"]
        role = caller.get("role")
        self.app.caller = UserAPIKeyAuth(
            user_id=caller.get("user_id"),
            team_id=caller.get("team_id"),
            user_role=None if role is None else LitellmUserRoles(role),
        )
        response = await self.client.request(
            "GET", "/user/filter/ui", params=query_params(step["params"])
        )
        await asyncio.sleep(0.01)
        outcome: dict[str, JsonValue] = {
            "status": response.status_code,
            "body": JSON.validate_json(response.text),
            "query": users.query,
        }
        return JSON.validate_python(outcome)


async def scenario(input_value: Input) -> list[JsonValue]:
    module = ProxyServer(PROXY_MODULE)
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = module
    module.proxy_logging_obj = FakeProxyLogging()
    app = App()
    transport = httpx.ASGITransport(app=app)
    try:
        async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
            world = World(app, module, client)
            return [await world.step(step) for step in input_value["steps"]]
    finally:
        if saved is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = saved


def run(input_value: Input) -> JsonValue:
    steps = asyncio.run(scenario(input_value))
    return JSON.validate_python(steps)
