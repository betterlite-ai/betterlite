import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, TypeAlias, TypeVar, overload

import litellm
import litellm.proxy.management_endpoints.jwt_key_mapping_endpoints as endpoints
from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from .fakes import (
    Answer,
    Call,
    Caller,
    Evictions,
    FakePrisma,
    FakeTable,
    Input,
    Route,
    Snapshot,
    StoreRow,
    snapshot,
)

litellm.suppress_debug_info = True

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
ROUTES: Final[dict[Route, tuple[str, str]]] = {
    "create": ("POST", "/jwt/key/mapping/new"),
    "update": ("POST", "/jwt/key/mapping/update"),
    "delete": ("POST", "/jwt/key/mapping/delete"),
    "list": ("GET", "/jwt/key/mapping/list"),
    "info": ("GET", "/jwt/key/mapping/info"),
}
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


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

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.user_api_key_cache: Evictions | None = None
        self.redis_usage_cache: None = None


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=LitellmUserRoles(caller["user_role"]),
        team_id=None,
    )


def url_of(path: str, query: dict[str, str]) -> str:
    if not query:
        return path
    pairs = [f"{name}={query[name]}" for name in sorted(query)]
    return f"{path}?{'&'.join(pairs)}"


def answer_for(call: Call) -> Answer:
    caller = caller_of(call["caller"])
    rows = call["rows"]
    table: FakeTable | None = None
    if rows is not None:
        table = FakeTable(
            [StoreRow(row) for row in rows], call["failure"], call["failure_kind"]
        )
    PROXY.prisma_client = None if table is None else FakePrisma(table)
    cache = Evictions(failing=call["cache_failure"])
    PROXY.user_api_key_cache = cache
    client = TestClient(App(caller), raise_server_exceptions=False)
    method, path = ROUTES[call["route"]]
    response = client.request(method, url_of(path, call["query"]), json=call["body"])
    database: list[Snapshot] | None = None
    if table is not None:
        database = [snapshot(row) for row in table.rows]
    calls: list[str] = []
    if table is not None:
        calls = table.events
    return {
        "status": response.status_code,
        "body": BODY.validate_json(response.content),
        "database": database,
        "calls": calls,
        "evictions": cache.keys,
    }


def run(input_value: Input) -> list[Answer]:
    return [
        answer_for(call) for call in input_value["calls"]
    ]
