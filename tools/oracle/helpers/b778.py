import asyncio
import json
from collections.abc import Mapping
from typing import Final, Literal, Protocol, cast

from litellm.caching.in_memory_cache import InMemoryCache
from litellm.models.verification_token import (
    LiteLLM_DeletedVerificationToken as DeletedToken,
)
from litellm.models.verification_token import (
    LiteLLM_VerificationToken,
)
from litellm.proxy import proxy_server
from litellm.proxy._types import (
    KeyRequest,
    LitellmUserRoles,
    ProxyException,
    UserAPIKeyAuth,
)
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints.key_management_endpoints import (
    info_key_fn,
    info_key_fn_v2,
)
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

OBJECT: Final = TypeAdapter(dict[str, JsonValue])
INFO: Final[TypeAdapter[dict[str, JsonValue] | list[dict[str, JsonValue]]]] = TypeAdapter(
    dict[str, JsonValue] | list[dict[str, JsonValue]]
)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Caller(TypedDict):
    role: str | None
    api_key: str | None
    user_id: str | None


class Input(TypedDict):
    route: Literal["get", "v2"]
    caller: Caller
    key: str | None
    keys: list[str] | None
    key_aliases: list[str] | None
    live: dict[str, JsonValue] | None
    deleted: dict[str, JsonValue] | None
    rows: list[dict[str, JsonValue]]
    alias_rows: list[dict[str, JsonValue]]
    windows: dict[str, float]
    model_spend: dict[str, float]


class ScriptedTable:
    def __init__(
        self,
        live: LiteLLM_VerificationToken | None,
        rows: list[LiteLLM_VerificationToken],
        deleted: DeletedToken | None,
        aliases: list[LiteLLM_VerificationToken],
    ) -> None:
        self.live = live
        self.rows = rows
        self.deleted = deleted
        self.aliases = aliases

    async def find_unique(
        self,
        where: Mapping[str, JsonValue] | None = None,
        include: Mapping[str, bool] | None = None,
    ) -> LiteLLM_VerificationToken | None:
        del where, include
        return self.live

    async def find_many(
        self,
        where: Mapping[str, JsonValue] | None = None,
        order: Mapping[str, str] | None = None,
        include: Mapping[str, bool] | None = None,
        take: int | None = None,
        skip: int | None = None,
    ) -> list[LiteLLM_VerificationToken]:
        del order, include, take, skip
        if where is None or "token" in where:
            return self.rows
        return self.aliases

    async def find_first(
        self,
        where: Mapping[str, JsonValue] | None = None,
        order: Mapping[str, str] | None = None,
    ) -> DeletedToken | None:
        del where, order
        return self.deleted


class EmptyTable:
    async def find_unique(self, **_: JsonValue) -> None:
        ...

    async def find_first(self, **_: JsonValue) -> None:
        ...

    async def find_many(self, **kwargs: JsonValue) -> list[JsonValue]:
        del kwargs
        return []

    async def group_by(self, **kwargs: JsonValue) -> list[JsonValue]:
        del kwargs
        return []


class FakeDb(PrismaWrapper):
    def __init__(self, tokens: ScriptedTable, empty: EmptyTable) -> None:
        self.tokens = tokens
        self.empty = empty

    @override
    def __getattr__(self, name: str) -> ScriptedTable | EmptyTable:
        if name in ("litellm_verificationtoken", "litellm_deletedverificationtoken"):
            return self.tokens
        return self.empty


class FakeClient(PrismaClient):
    def __init__(self, db: FakeDb) -> None:
        self.db = db


def entry_view(entry: dict[str, JsonValue]) -> JsonValue:
    view: dict[str, JsonValue] = {
        "has_token": "token" in entry,
        "status": entry.get("status"),
        "user_id": entry.get("user_id"),
        "key_alias": entry.get("key_alias"),
        "deleted_by": entry.get("deleted_by"),
        "model_max_budget_usage": entry.get("model_max_budget_usage"),
        "budget_limits_usage": entry.get("budget_limits_usage"),
    }
    return view


def response_view(raw: JsonValue) -> JsonValue:
    payload = OBJECT.validate_python(raw)
    raw_info = payload.get("info")
    missing: list[dict[str, JsonValue]] = []
    info = INFO.validate_python(missing if raw_info is None else raw_info)
    entries: list[JsonValue] = []
    match info:
        case list() as items:
            entries.extend(entry_view(item) for item in items)
        case dict() as fields:
            entries.append(entry_view(fields))
    view: dict[str, JsonValue] = {"key": payload.get("key"), "entries": entries}
    return view


def error_view(failure: ProxyException) -> JsonValue:
    view: dict[str, JsonValue] = {
        "message": failure.message,
        "type": failure.type,
        "param": failure.param,
        "code": failure.code,
    }
    return view


def build_auth(caller: Caller) -> UserAPIKeyAuth:
    role = caller["role"]
    return UserAPIKeyAuth(
        api_key=caller["api_key"],
        user_id=caller["user_id"],
        user_role=None if role is None else LitellmUserRoles(role),
    )


def live_row(row: dict[str, JsonValue] | None) -> LiteLLM_VerificationToken | None:
    if row is None:
        return None
    return LiteLLM_VerificationToken.model_validate(row)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/verification_token.py#L16


def deleted_row(
    row: dict[str, JsonValue] | None,
) -> DeletedToken | None:
    if row is None:
        return None
    return DeletedToken.model_validate(row)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/verification_token.py#L69


def build_table(data: Input) -> ScriptedTable:
    rows = [
        LiteLLM_VerificationToken.model_validate(row)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/verification_token.py#L16
        for row in data["rows"]
    ]
    alias_rows = [
        LiteLLM_VerificationToken.model_validate(row)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/verification_token.py#L16
        for row in data["alias_rows"]
    ]
    return ScriptedTable(
        live_row(data["live"]),
        rows,
        deleted_row(data["deleted"]),
        alias_rows,
    )


def seed_spend(data: Input) -> None:
    memory = InMemoryCache()
    writer = cast(CacheWriter, memory)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/caching/in_memory_cache.py#L158
    for counter_key, amount in data["windows"].items():
        writer.set_cache(counter_key, amount)
        writer.set_cache(f"spend_db_floor:{counter_key}", amount)
    for counter_key, amount in data["model_spend"].items():
        writer.set_cache(counter_key, amount)
    proxy_server.spend_counter_cache.in_memory_cache = memory
    proxy_server.spend_counter_cache.redis_cache = None


def install(data: Input) -> UserAPIKeyAuth:
    proxy_server.prisma_client = FakeClient(FakeDb(build_table(data), EmptyTable()))
    seed_spend(data)
    return build_auth(data["caller"])


class CacheWriter(Protocol):
    def set_cache(self, key: str, value: JsonValue) -> None: ...


async def scenario(data: Input) -> JsonValue:
    auth = install(data)
    if data["route"] == "get":
        try:
            result = JSON.validate_json(json.dumps(await info_key_fn(key=data["key"], user_api_key_dict=auth), default=dict))  # type: ignore[misc]  # noqa: E501  # pyright: ignore[reportAny, reportArgumentType, reportUnknownArgumentType, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L4348
        except ProxyException as failure:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            return error_view(failure)
        return response_view(result)
    request = KeyRequest(keys=data["keys"], key_aliases=data["key_aliases"])
    try:
        result = JSON.validate_json(json.dumps(await info_key_fn_v2(data=request, user_api_key_dict=auth), default=dict))  # type: ignore[misc]  # noqa: E501  # pyright: ignore[reportAny, reportArgumentType, reportUnknownArgumentType, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L4254
    except ProxyException as failure:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return error_view(failure)
    return response_view(result)


def run(input_value: Input) -> JsonValue:
    outcome: JsonValue = asyncio.run(scenario(input_value))
    return outcome
