from collections.abc import Awaitable, Callable
from datetime import datetime
from typing import Protocol, TypeAlias, TypeVar, cast, overload

from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy._types import ProxyException, UserAPIKeyAuth
from litellm.proxy.management_endpoints import key_management_endpoints
from litellm.proxy.management_endpoints.key_management_endpoints import router
from litellm.proxy.utils import hash_token as litellm_hash_token
from pydantic import JsonValue
from typing_extensions import override

from .types import JSON, PROXY_MODULE, Answer, Input, RecordFields
from .world import (
    BudgetRelation,
    EventLog,
    FrozenNow,
    KeyRow,
    KeyTable,
    Prisma,
    ProxyConfig,
    ProxyLogging,
    ProxyServer,
    RecordingCache,
    RedisUsage,
    SpendCache,
    TeamTable,
    UpdatedRow,
    install_proxy,
    restore_proxy,
)

AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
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
        self.include_router(router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def key_row(fields: RecordFields | None) -> KeyRow | None:
    if fields is None:
        return None
    budget_max = fields.get("budget_max_budget")
    relation = None if budget_max is None else BudgetRelation(max_budget=budget_max)
    return KeyRow(
        spend=fields.get("spend"),
        max_budget=fields.get("max_budget"),
        team_id=fields.get("team_id"),
        budget_limits=fields.get("budget_limits"),
        litellm_budget_table=relation,
    )


def updated_row(row: KeyRow | None) -> UpdatedRow | None:
    if row is None:
        return None
    return UpdatedRow(max_budget=row.max_budget, budget_reset_at=None)


def proxy_body(failure: ProxyException) -> JsonValue:
    detail: JsonValue = {
        "message": failure.message,
        "type": failure.type,
        "param": failure.param,
        "code": failure.code,
    }
    return {"error": detail}


PROXY_ERROR: type[ProxyException] = ProxyException


class EndpointClock(Protocol):
    datetime: FrozenNow | type[datetime]


def run_input(input_value: Input, answer: UserAPIKeyAuth) -> Answer:
    log = EventLog()
    row = key_row(input_value["record"])
    key_table = KeyTable(
        row=row,
        log=log,
        fail_find=input_value.get("fail_find") is True,
        fail_spend=input_value.get("fail_spend") is True,
        fail_windows=input_value.get("fail_windows") is True,
        updated=updated_row(row),
    )
    prisma = Prisma(key_table, TeamTable(team=input_value["team"], log=log))
    module = ProxyServer(PROXY_MODULE)
    module.hash_token = litellm_hash_token
    module.general_settings = {}
    module.proxy_config = ProxyConfig(config={})
    module.proxy_logging_obj = ProxyLogging()
    if input_value.get("database") is not False:
        module.prisma_client = prisma
    module.user_api_key_cache = RecordingCache(log)
    module.spend_counter_cache = SpendCache(log, failing=input_value.get("fail_redis") is True)
    module.redis_usage_cache = RedisUsage(log)
    saved = install_proxy(module)
    frozen = FrozenNow(datetime.fromisoformat(input_value["now"]))
    endpoints = cast(EndpointClock, key_management_endpoints)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L6107-L6131
    endpoints.datetime = frozen
    try:
        app = App(answer)
        client = TestClient(app, raise_server_exceptions=True)
        path = f"/key/{input_value['key']}/reset_spend"
        try:
            response = client.post(path, json=input_value["body"])
        except PROXY_ERROR as failure:
            return {"status": 500, "body": proxy_body(failure), "events": log.events}
        body = JSON.validate_json(response.content)
        return {"status": response.status_code, "body": body, "events": log.events}
    finally:
        endpoints.datetime = datetime
        restore_proxy(saved)
