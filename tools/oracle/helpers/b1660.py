import asyncio
import os
import sys
from dataclasses import dataclass
from types import ModuleType
from typing import Final, Literal, TypedDict

import httpx
from fastapi import FastAPI
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.config_resolvers import SettingsStore
from litellm.proxy.ui_crud_endpoints import proxy_setting_endpoints as route
from pydantic import JsonValue, TypeAdapter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PTU_ENV: Final = "LITELLM_ENABLE_PTU_COST_ATTRIBUTION"
JSON: Final = TypeAdapter(JsonValue)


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


class SettingsWrite(TypedDict):
    ui_settings: str


class SettingsCreate(SettingsWrite):
    id: str


class SettingsUpsert(TypedDict):
    create: SettingsCreate
    update: SettingsWrite


class Row:
    def __init__(self, ui_settings: JsonValue) -> None:
        self.ui_settings = ui_settings


class FakeTable:
    def __init__(self, row: Row | None) -> None:
        self.row = row

    async def find_unique(self, **_kwargs: JsonValue) -> Row | None:
        if self.row is None:
            return None
        return self.row

    async def upsert(self, data: SettingsUpsert, **_kwargs: JsonValue) -> Row:
        row = Row(data["create"]["ui_settings"])
        self.row = row
        return row


class FakeDb:
    def __init__(self, table: FakeTable) -> None:
        self.litellm_uisettings = table


class FakePrisma:
    def __init__(self, table: FakeTable) -> None:
        self.db = FakeDb(table)
        self.writer_db = FakeDb(table)


class FakeCache:
    def __init__(self) -> None:
        self.calls: list[tuple[dict[str, JsonValue], int]] = []

    async def async_set_cache(
        self,
        value: dict[str, JsonValue],
        ttl: int,
        **_kwargs: JsonValue,
    ) -> None:
        self.calls.append((value, ttl))


class FakeProxyConfig:
    def __init__(self, settings: SettingsStore) -> None:
        self.settings = settings


class FakeAudit:
    def __init__(self) -> None:
        self.calls: list[tuple[dict[str, JsonValue], dict[str, JsonValue]]] = []

    async def __call__(
        self,
        before_value: dict[str, JsonValue],
        after_value: dict[str, JsonValue],
        **_kwargs: JsonValue,
    ) -> None:
        self.calls.append((before_value, after_value))


class Caller:
    def __init__(self, role: str) -> None:
        self.role = role

    async def __call__(self) -> UserAPIKeyAuth:
        return UserAPIKeyAuth(user_id="admin", user_role=LitellmUserRoles(self.role))


class ProxyServer(ModuleType):
    prisma_client: FakePrisma | None = None
    proxy_config: FakeProxyConfig | None = None
    general_settings: SettingsStore | None = None
    user_api_key_cache: FakeCache | None = None
    store_model_in_db: bool = False
    create_config_audit_log: FakeAudit | None = None
    redis_usage_cache: None = None


def proxy_module(
    prisma: FakePrisma | None,
    settings: SettingsStore,
    cache: FakeCache,
    *,
    store_model_in_db: bool,
    audit: FakeAudit,
) -> ProxyServer:
    module = ProxyServer(PROXY_MODULE)
    module.prisma_client = prisma
    module.proxy_config = FakeProxyConfig(settings)
    module.general_settings = settings
    module.user_api_key_cache = cache
    module.store_model_in_db = store_model_in_db
    module.create_config_audit_log = audit
    module.redis_usage_cache = None
    return module


def prepare_environment(input_value: Input) -> None:
    declared = input_value["ptu_env"]
    if declared is None:
        if PTU_ENV in os.environ:
            del os.environ[PTU_ENV]
        return
    os.environ[PTU_ENV] = declared


def restore_proxy(saved: ModuleType | None) -> None:
    if saved is None:
        del sys.modules[PROXY_MODULE]
        return
    sys.modules[PROXY_MODULE] = saved


def stored_value(table: FakeTable) -> JsonValue:
    row = table.row
    if row is None:
        return None
    match row.ui_settings:
        case str():
            return JSON.validate_json(row.ui_settings)
        case None | bool() | int() | float() | list() | dict():
            return row.ui_settings


def app_with_router() -> FastAPI:
    app = FastAPI()
    app.include_router(route.router)
    return app


@dataclass
class World:
    app: FastAPI
    table: FakeTable
    cache: FakeCache
    audit: FakeAudit
    settings: SettingsStore

    async def exchange(self, client: httpx.AsyncClient, step: Step) -> tuple[int, JsonValue]:
        if step["action"] == "get":
            response = await client.get("/get/ui_settings")
        else:
            self.app.dependency_overrides[user_api_key_auth] = Caller(step["role"])
            response = await client.patch("/update/ui_settings", json=step["body"])
        return (response.status_code, JSON.validate_json(response.text))

    async def step(self, client: httpx.AsyncClient, step: Step) -> JsonValue:
        status, body = await self.exchange(client, step)
        await asyncio.sleep(0.01)
        result: dict[str, JsonValue] = {
            "status": status,
            "body": body,
            "cache": [
                {"settings": settings, "ttl": float(ttl)}
                for settings, ttl in self.cache.calls
            ],
            "audit": [
                {
                    "param": "ui_settings",
                    "action": "updated",
                    "table": "LiteLLM_UISettings",
                    "before": before,
                    "after": after,
                }
                for before, after in self.audit.calls
            ],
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
    module = proxy_module(
        prisma,
        settings,
        cache,
        store_model_in_db=input_value["store_model_in_db"],
        audit=audit,
    )
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = module
    app = app_with_router()
    world = World(app, table, cache, audit, settings)
    try:
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
            answers: list[JsonValue] = []
            for step in input_value["steps"]:
                answers.append(await world.step(client, step))
            return answers
    finally:
        restore_proxy(saved)


def run(input_value: Input) -> JsonValue:
    prepare_environment(input_value)
    return asyncio.run(scenario(input_value))
