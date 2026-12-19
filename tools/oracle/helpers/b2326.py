import asyncio
import hashlib
import json
import sys
from contextlib import redirect_stdout
from datetime import datetime, tzinfo
from functools import partial
from typing import ClassVar, Final, Self, cast

from litellm.caching.in_memory_cache import InMemoryCache
from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.end_user import LiteLLM_EndUserTable
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy import proxy_server
from litellm.proxy._types import (
    LiteLLM_VerificationTokenView,
    ProxyErrorTypes,
    ProxyException,
    UserAPIKeyAuth,
)
from litellm.proxy.auth import user_api_key_auth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache, end_user_cache_key
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter
from starlette.requests import Request
from starlette.types import Message
from typing_extensions import TypedDict, override

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
JWT_HINT: Final = "This key has the structure of a JWT"
# 2026-06-01T12:00:00+00:00, the instant every case fixes
FIXED_EPOCH: Final = 1780315200.0
# a scheduled cache task runs on the next loop turns, so the read waits through several
TURNS: Final = 8


class TokenSpec(TypedDict):
    token: str
    user_id: str | None
    blocked: bool | None
    expires: str | None


class EndUserSpec(TypedDict):
    user_id: str
    tpm_limit: int | None
    rpm_limit: int | None
    tpd_limit: int | None


class UserSpec(TypedDict):
    user_id: str
    scim_active: bool | None


class Input(TypedDict):
    presented: str
    master_key: str
    has_database: bool
    route: str
    now: str
    cached_token: TokenSpec | None
    db_token: TokenSpec | None
    end_user_row: EndUserSpec | None
    user_row: UserSpec | None


class TokenOut(TypedDict):
    api_key: str | None
    user_id: str | None
    user_role: str | None
    end_user_id: str | None
    end_user_tpm_limit: int | None
    end_user_rpm_limit: int | None
    end_user_tpd_limit: int | None


class CacheOut(TypedDict):
    hashed_token: str
    api_key: str | None
    user_id: str | None
    user_role: str | None


class FailureOut(TypedDict):
    type: str
    param: str | None
    code: str
    status: int | None
    hint: bool


class Report(TypedDict):
    outcome: str
    token: TokenOut | None
    failure: FailureOut | None
    cache: CacheOut | None


class Clock:
    moment: ClassVar[datetime | None] = None


def fixed_now() -> datetime:
    moment = Clock.moment
    if moment is None:
        raise RuntimeError("the clock is not fixed")
    return moment


# the expiry check's isinstance must keep admitting pydantic's plain datetimes
class ClockMeta(type):
    @override
    def __instancecheck__(cls, instance: JsonValue | datetime) -> bool:
        return isinstance(instance, datetime)  # ast-grep-ignore: no-isinstance


class FixedClock(datetime, metaclass=ClockMeta):
    @classmethod
    @override
    def now(cls, tz: tzinfo | None = None) -> Self:
        return cls.fromtimestamp(fixed_now().timestamp(), tz)


class Body:
    def __init__(self, body: bytes) -> None:
        self.body = body

    async def __call__(self) -> Message:
        return {"type": "http.request", "body": self.body, "more_body": False}


def digest(text: str) -> str:
    encoded = text.encode()
    return hashlib.sha256(encoded).hexdigest()


def expires_at(row: TokenSpec) -> datetime | None:
    text = row["expires"]
    if text is None:
        return None
    return datetime.fromisoformat(text)


# the combined_view row IdentityStore reads for a key that is not in the cache
class DatabaseMarker:
    def __init__(self, row: TokenSpec | None) -> None:
        self.row: Final = row

    async def get_data(
        self,
        token: str,
        table_name: str,
        **_kwargs: JsonValue,
    ) -> LiteLLM_VerificationTokenView:
        del token
        if table_name != "combined_view":
            raise RuntimeError(f"unexpected table {table_name}")
        row = self.row
        if row is None:
            raise RuntimeError("the key is not in the database")
        return LiteLLM_VerificationTokenView.model_validate(row)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3283-L3353


def token_fields(token: UserAPIKeyAuth) -> TokenOut:
    encoded = token.model_dump_json()
    return TypeAdapter(TokenOut).validate_json(encoded)


async def settle() -> None:
    for _turn in range(TURNS):
        await asyncio.sleep(0)


async def answered(input_value: Input) -> Report:
    Clock.moment = datetime.fromisoformat(input_value["now"])
    cache = UserApiKeyCache(in_memory_cache=InMemoryCache(clock=partial(float, FIXED_EPOCH)))
    proxy_server.master_key = input_value["master_key"]
    proxy_server.general_settings = {}
    marker = None if not input_value["has_database"] else DatabaseMarker(input_value["db_token"])
    proxy_server.prisma_client = cast(PrismaClient | None, marker)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2609
    proxy_server.user_api_key_cache = cache
    user_api_key_auth.datetime = FixedClock  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L2387-L2406
    end_user_row = input_value["end_user_row"]
    if end_user_row is not None:
        budget = LiteLLM_BudgetTable(
            tpm_limit=end_user_row["tpm_limit"],
            rpm_limit=end_user_row["rpm_limit"],
            tpd_limit=end_user_row["tpd_limit"],
        )
        end_user = LiteLLM_EndUserTable(
            user_id=end_user_row["user_id"],
            blocked=False,
            litellm_budget_table=budget,
        )
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=end_user_cache_key(end_user_row["user_id"]),
            value=end_user,
            model_type=LiteLLM_EndUserTable,
        )
    user_row = input_value["user_row"]
    if user_row is not None:
        active = user_row["scim_active"]
        metadata = None if active is None else {"scim_active": active}
        user = LiteLLM_UserTable(user_id=user_row["user_id"], metadata=metadata)
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=user_row["user_id"],
            value=user,
            model_type=LiteLLM_UserTable,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/user.py#L19
        )
    cached_row = input_value["cached_token"]
    if cached_row is not None:
        cached_token = UserAPIKeyAuth(
            token=cached_row["token"],
            user_id=cached_row["user_id"],
            blocked=cached_row["blocked"],
            expires=expires_at(cached_row),
        )
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=digest(input_value["presented"]),
            value=cached_token,
            model_type=UserAPIKeyAuth,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
        )
    scope: dict[str, str | bytes | list[tuple[bytes, bytes]]] = {
        "type": "http",
        "method": "POST",
        "path": input_value["route"],
        "headers": [(b"content-type", b"application/json")],
        "query_string": b"",
    }
    body_fields: dict[str, str] = {} if end_user_row is None else {"user": end_user_row["user_id"]}
    body = json.dumps(body_fields).encode()
    request = Request(scope=scope, receive=Body(body))
    bearer = f"Bearer {input_value['presented']}"
    try:
        authenticated: UserAPIKeyAuth = await user_api_key_auth.user_api_key_auth(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3432-L3441
            request=request, api_key=bearer
        )
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        await settle()
        code = error.code
        return {
            "outcome": "failure",
            "token": None,
            "failure": {
                "type": ProxyErrorTypes(error.type).value,
                "param": error.param,
                "code": code,
                "status": int(code) if code.isdigit() else None,
                "hint": JWT_HINT in error.message,
            },
            "cache": None,
        }
    await settle()
    hashed = digest(input_value["master_key"])
    cached = await cache.async_get_cache(key=hashed, model_type=UserAPIKeyAuth)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
    cache_out: CacheOut | None = None
    if cached is not None:
        cached_fields = token_fields(cached)
        cache_out = {
            "hashed_token": hashed,
            "api_key": cached_fields["api_key"],
            "user_id": cached_fields["user_id"],
            "user_role": cached_fields["user_role"],
        }
    return {
        "outcome": "success",
        "token": token_fields(authenticated),
        "failure": None,
        "cache": cache_out,
    }


def run(input_value: Input) -> JsonValue:
    # LiteLLM routes invalid-key warnings to stdout; reserve it for the oracle JSON.
    with redirect_stdout(sys.stderr):
        answer = asyncio.run(answered(input_value))
    return JSON.validate_python(answer)
