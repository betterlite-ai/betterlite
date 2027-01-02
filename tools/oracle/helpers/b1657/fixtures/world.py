import copy
import sys
from collections.abc import Awaitable, Callable, Generator
from contextlib import contextmanager
from decimal import Decimal
from types import ModuleType
from typing import Final, TypeAlias, TypedDict, TypeVar, overload

import httpx
from fastapi import FastAPI, Request
from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import UpdateTeamRequest, UserAPIKeyAuth
from litellm.proxy.ui_crud_endpoints import proxy_setting_endpoints
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

JSON: Final = TypeAdapter(JsonValue)
BAD_REQUEST: Final = 400
PROXY: Final = "litellm.proxy.proxy_server"
TEAMS: Final = "litellm.proxy.management_endpoints.team_endpoints"
AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class Input(TypedDict):
    path: str
    body: str | None
    config: dict[str, JsonValue]
    teams: list[str]
    organizations: list[str]
    connected: bool
    enabled: bool
    failed_team: str | None
    fail_save: bool


class Config:
    def __init__(self, value: Input) -> None:
        self.stored = value["config"]
        self.fail_save = value["fail_save"]
        self.reloads = 0
        self.published: dict[str, JsonValue] = {}

    async def get_config(self) -> dict[str, JsonValue]:
        self.reloads += 1
        return copy.deepcopy(self.stored)

    async def save_config(self, *, new_config: dict[str, JsonValue]) -> None:
        self.published = TypeAdapter(dict[str, JsonValue]).validate_python(
            new_config["litellm_settings"]
        )
        if self.fail_save:
            raise RuntimeError("injected save failure")
        self.stored = new_config


class TeamTable:
    def __init__(self, teams: list[str]) -> None:
        self.teams = [LiteLLM_TeamTable(team_id=team) for team in teams]
        self.reads = 0

    async def find_many(
        self, *, where: dict[str, dict[str, list[str]]], **_kwargs: JsonValue
    ) -> list[LiteLLM_TeamTable]:
        self.reads += 1
        return [team for team in self.teams if team.team_id in where["team_id"]["in"]]


class OrganizationTable:
    def __init__(self, organizations: list[str]) -> None:
        self.ids = organizations

    async def find_unique(self, *, where: dict[str, str]) -> dict[str, str] | None:
        if where["organization_id"] in self.ids:
            return where
        return None


class Database:
    def __init__(self, value: Input) -> None:
        self.litellm_teamtable = TeamTable(value["teams"])
        self.litellm_organizationtable = OrganizationTable(value["organizations"])


class Prisma:
    def __init__(self, value: Input) -> None:
        self.db = Database(value)
        self.writer_db = self.db


class Proxy(ModuleType):
    def __init__(self, value: Input) -> None:
        super().__init__(PROXY)
        self.proxy_config = Config(value)
        self.store_model_in_db = value["enabled"]
        self.prisma_client = Prisma(value) if value["connected"] else None

    async def create_config_audit_log(
        self,
        *,
        param_name: str,
        action: str,
        before_value: JsonValue,
        after_value: JsonValue,
        user_api_key_dict: UserAPIKeyAuth,
    ) -> None:
        del param_name, action, before_value, after_value, user_api_key_dict


class TeamModule(ModuleType):
    def __init__(self, failed: str | None) -> None:
        super().__init__(TEAMS)
        self.failed = failed
        self.budgets: dict[str, str | None] = {}

    async def update_team(
        self, *, data: UpdateTeamRequest, user_api_key_dict: UserAPIKeyAuth, http_request: Request
    ) -> None:
        del user_api_key_dict, http_request
        if data.team_id == self.failed:
            raise RuntimeError("injected team failure")
        amount = data.team_member_budget
        self.budgets[data.team_id] = (
            None if amount is None else format(Decimal(str(amount)).normalize(), "f")
        )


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
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(proxy_setting_endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return UserAPIKeyAuth(user_id="actor")


class Answer(TypedDict):
    status: int
    body: JsonValue
    runtime: JsonValue
    budgets: dict[str, str | None]
    reloads: int
    team_reads: int


@contextmanager
def proxy_modules(*modules: ModuleType) -> Generator[None]:
    saved = sys.modules.copy()
    try:
        for module in modules:
            sys.modules[module.__name__] = module
        yield
    finally:
        sys.modules.clear()
        sys.modules.update(saved)


async def observe(value: Input) -> Answer:
    proxy = Proxy(value)
    team = TeamModule(value["failed_team"])
    transport = httpx.ASGITransport(app=App(), raise_app_exceptions=False)
    with proxy_modules(proxy, team):
        async with httpx.AsyncClient(transport=transport, base_url="http://oracle") as client:
            body = value["body"]
            response = await client.request(
                "GET" if body is None else "PATCH",
                value["path"],
                content=body,
                headers={"content-type": "application/json"},
            )
    key = (
        "default_internal_user_params"
        if "internal_user" in value["path"]
        else "default_team_params"
    )
    runtime = proxy.proxy_config.published.get(key)
    return {
        "status": response.status_code,
        "body": JSON.validate_json(response.content)
        if response.status_code < BAD_REQUEST
        else None,
        "runtime": runtime,
        "budgets": team.budgets,
        "reloads": proxy.proxy_config.reloads,
        "team_reads": (
            0 if proxy.prisma_client is None else proxy.prisma_client.db.litellm_teamtable.reads
        ),
    }
