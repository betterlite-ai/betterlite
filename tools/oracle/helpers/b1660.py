import asyncio
import os
import sys
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from types import ModuleType
from typing import Final, Literal, Protocol, TypeAlias, TypedDict, TypeVar, overload

import httpx
from fastapi import FastAPI, Request
from litellm.caching.redis_cache import RedisCache
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.config_resolvers import SettingsStore
from litellm.proxy.ui_crud_endpoints import proxy_setting_endpoints as route
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PTU_ENV: Final = "LITELLM_ENABLE_PTU_COST_ATTRIBUTION"
JSON: Final = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class Step(TypedDict):
    action: Literal["get", "patch"]
    body: dict[str, JsonValue]
    role: str


class Input(TypedDict):
    database: bool
    row_present: bool
    stored: JsonValue
    yaml: dict[str, JsonValue]
    store_model_in_db: bool
    ptu_env: str | None
    steps: list[Step]


@dataclass
class Row:
    ui_settings: JsonValue


class FakeTable:
    def __init__(self, row: Row | None) -> None:
        self.row = row

    async def find_unique(self, **_kwargs: JsonValue) -> Row | None:
        if self.row is None:
            return None
        return self.row

    async def upsert(self, data: dict[str, dict[str, JsonValue]], **_kwargs: JsonValue) -> Row:
        row = Row(data["create"]["ui_settings"])
        self.row = row
        return row


@dataclass
class FakeDb:
    litellm_uisettings: FakeTable


class FakePrisma:
    def __init__(self, table: FakeTable) -> None:
        self.db = FakeDb(table)
        self.writer_db = self.db


class CacheApi(Protocol):
    async def async_set_cache(
        self, value: dict[str, JsonValue], ttl: int, **_kwargs: JsonValue) -> None: ...


class FakeCache(CacheApi):
    def __init__(self) -> None:
        self.calls: list[JsonValue] = []

    @override
    async def async_set_cache(
        self, value: dict[str, JsonValue], ttl: int, **_kwargs: JsonValue) -> None:
        self.calls.append({"settings": value, "ttl": float(ttl)})


@dataclass
class FakeProxyConfig:
    settings: SettingsStore


class FakeAudit:
    def __init__(self) -> None:
        self.calls: list[JsonValue] = []

    async def __call__(
        self, before_value: dict[str, JsonValue], after_value: dict[str, JsonValue],
        **_kwargs: JsonValue,
    ) -> None:
        self.calls.append({"before": before_value, "after": after_value})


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
        self.caller = UserAPIKeyAuth(user_id="admin")
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(route.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


class ProxyServer(ModuleType):
    prisma_client: FakePrisma | None = None
    proxy_config: FakeProxyConfig | None = None
    general_settings: SettingsStore | None = None
    user_api_key_cache: FakeCache | None = None
    store_model_in_db: bool = False
    create_config_audit_log: FakeAudit | None = None
    redis_usage_cache: RedisCache | None = None


def stored_value(table: FakeTable) -> JsonValue:
    if table.row is None:
        return None
    match table.row.ui_settings:
        case str():
            return JSON.validate_json(table.row.ui_settings)
        case None | bool() | int() | float() | list() | dict():
            return table.row.ui_settings


@dataclass
class World:
    app: App
    table: FakeTable
    cache: FakeCache
    audit: FakeAudit
    settings: SettingsStore

    async def step(self, client: httpx.AsyncClient, step: Step) -> JsonValue:
        if step["action"] == "get":
            response = await client.get("/get/ui_settings")
        else:
            self.app.caller = UserAPIKeyAuth(user_role=LitellmUserRoles(step["role"]))
            response = await client.patch("/update/ui_settings", json=step["body"])
        await asyncio.sleep(0.01)
        result: dict[str, JsonValue] = {
            "status": response.status_code,
            "body": JSON.validate_json(response.text),
            "cache": list(self.cache.calls),
            "audit": list(self.audit.calls),
            "stored": stored_value(self.table),
            "general": dict(self.settings),
        }
        self.cache.calls.clear()
        self.audit.calls.clear()
        return result


async def scenario(input_value: Input) -> list[JsonValue]:
    settings = SettingsStore("general_settings")
    settings.load_yaml(input_value["yaml"])
    row = Row(input_value["stored"]) if input_value["row_present"] else None
    table = FakeTable(row)
    cache = FakeCache()
    audit = FakeAudit()
    prisma = FakePrisma(table) if input_value["database"] else None
    module = ProxyServer(PROXY_MODULE)
    module.prisma_client = prisma
    module.proxy_config = FakeProxyConfig(settings)
    module.general_settings = settings
    module.user_api_key_cache = cache
    module.store_model_in_db = input_value["store_model_in_db"]
    module.create_config_audit_log = audit
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = module
    app = App()
    world = World(app, table, cache, audit, settings)
    try:
        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://test"
        ) as client:
            return [await world.step(client, step) for step in input_value["steps"]]
    finally:
        if saved is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = saved


def run(input_value: Input) -> JsonValue:
    declared = input_value["ptu_env"]
    if declared is not None:
        os.environ[PTU_ENV] = declared
    elif PTU_ENV in os.environ:
        del os.environ[PTU_ENV]
    return asyncio.run(scenario(input_value))
