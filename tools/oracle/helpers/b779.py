import asyncio
from typing import Final

from litellm.proxy import proxy_server
from litellm.proxy._types import (
    LitellmUserRoles,
    ProxyException,
    RegenerateKeyRequest,
    UserAPIKeyAuth,
)
from litellm.proxy.management_endpoints.key_management_endpoints import regenerate_key_fn
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict

REGENERATE: Final[TypeAdapter[RegenerateKeyRequest]] = TypeAdapter(RegenerateKeyRequest)


class Caller(TypedDict):
    role: str | None
    api_key: str | None
    user_id: str | None


class Input(TypedDict):
    caller: Caller
    key: str | None
    data: dict[str, JsonValue] | None


def build_auth(caller: Caller) -> UserAPIKeyAuth:
    role = caller["role"]
    return UserAPIKeyAuth(
        api_key=caller["api_key"],
        user_id=caller["user_id"],
        user_role=None if role is None else LitellmUserRoles(role),
    )


def error_view(failure: ProxyException) -> JsonValue:
    view: dict[str, JsonValue] = {
        "type": failure.type,
        "param": failure.param,
        "code": failure.code,
    }
    return view


def install() -> None:
    proxy_server.premium_user = False
    proxy_server.master_key = None
    proxy_server.prisma_client = None


async def scenario(data: Input) -> JsonValue:
    install()
    auth = build_auth(data["caller"])
    raw = data["data"]
    request = None if raw is None else REGENERATE.validate_python(raw)
    try:
        await regenerate_key_fn(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L5727
            key=data["key"], data=request, user_api_key_dict=auth
        )
    except ProxyException as failure:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return error_view(failure)
    view: dict[str, JsonValue] = {"type": None, "param": None, "code": None}
    return view


def run(input_value: Input) -> JsonValue:
    outcome: JsonValue = asyncio.run(scenario(input_value))
    return outcome
