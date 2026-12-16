import asyncio
import json
from collections.abc import Callable
from typing import Final, Literal, Protocol, TypedDict, cast

from litellm.caching.dual_cache import DualCache
from litellm.models.end_user import LiteLLM_EndUserTable
from litellm.proxy import proxy_server
from litellm.proxy._experimental.mcp_server.mcp_server_manager import global_mcp_server_manager
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache, end_user_cache_key
from litellm.proxy.guardrails.guardrail_hooks.mcp_end_user_permission.mcp_end_user_permission import (
    MCPEndUserPermissionGuardrail,
)
from litellm.proxy.guardrails.guardrail_hooks.mcp_security import initialize_guardrail
from litellm.proxy.utils import PrismaClient
from litellm.types.guardrails import Guardrail, LitellmParams
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException


class Server(TypedDict):
    server_id: str
    name: str
    transport: str
    access_groups: list[str]


class Permission(TypedDict):
    object_permission_id: str
    mcp_servers: list[str]
    mcp_access_groups: list[str]


class User(TypedDict):
    user_id: str
    blocked: bool
    object_permission: Permission


class PermissionCall(TypedDict):
    function: Literal["permission"]
    row: User
    lookup_failure: bool
    request_data: dict[str, JsonValue]
    tools: list[JsonValue]
    servers: list[Server]


class SecurityCall(TypedDict):
    function: Literal["security"]
    on_violation: Literal["alert", "block", "warn", "end_session"] | None
    tools: list[JsonValue]
    servers: list[Server]


class Tools(TypedDict):
    tools: list[JsonValue]


class Blocked(TypedDict):
    status: int
    detail: JsonValue


class PermissionHook(Protocol):
    async def apply_guardrail(
        self, inputs: Tools, request_data: dict[str, JsonValue], input_type: Literal["request"]
    ) -> Tools: ...


class SecurityHook(Protocol):
    async def async_pre_call_hook(
        self, user_api_key_dict: UserAPIKeyAuth, cache: DualCache, data: Tools, call_type: str
    ) -> Tools: ...


class StubClient(PrismaClient):
    def __init__(self) -> None:
        pass


class Cache:
    def __init__(self, call: PermissionCall) -> None:
        self.row = call["row"]
        self.fail = call["lookup_failure"]

    async def async_get_cache(
        self, key: str, model_type: type[LiteLLM_EndUserTable]
    ) -> LiteLLM_EndUserTable:
        if self.fail:
            raise RuntimeError("cache read failed")
        if key != end_user_cache_key(self.row["user_id"]):
            raise KeyError(key)
        return model_type.model_validate(self.row)


SERVERS: Final[TypeAdapter[list[MCPServer]]] = TypeAdapter(list[MCPServer])


async def filter_tools(call: PermissionCall) -> Tools:
    proxy_server.prisma_client = StubClient()
    proxy_server.user_api_key_cache = cast(UserApiKeyCache, Cache(call))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L155-L175
    factory = cast(Callable[[], PermissionHook], MCPEndUserPermissionGuardrail)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/guardrails/guardrail_hooks/mcp_end_user_permission/mcp_end_user_permission.py#L43-L59
    return await factory().apply_guardrail(
        Tools(tools=call["tools"]), call["request_data"], "request"
    )


async def validate_servers(call: SecurityCall) -> Tools | Blocked:
    params = LitellmParams(
        guardrail="mcp_security", mode="pre_call", default_on=True,
        on_violation=call["on_violation"],
    )
    config: Guardrail = {"guardrail_name": "gateway", "litellm_params": params}
    guard = cast(SecurityHook, initialize_guardrail(params, config))  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/guardrails/guardrail_hooks/mcp_security/__init__.py#L14-L33
    try:
        return await guard.async_pre_call_hook(
            UserAPIKeyAuth(), DualCache(), Tools(tools=call["tools"]), "completion"
        )
    except HTTPException as error:
        detail = TypeAdapter(JsonValue).validate_json(json.dumps(error.detail))
        return Blocked(status=error.status_code, detail=detail)


def run(input_value: PermissionCall | SecurityCall) -> Tools | Blocked:
    servers = SERVERS.validate_python(input_value["servers"])
    manager = global_mcp_server_manager
    config, registry = manager.config_mcp_servers, manager.registry
    client, cache = proxy_server.prisma_client, proxy_server.user_api_key_cache
    manager.config_mcp_servers = {server.server_id: server for server in servers}
    manager.registry = {}
    try:
        match input_value["function"]:
            case "permission":
                return asyncio.run(filter_tools(input_value))
            case "security":
                return asyncio.run(validate_servers(input_value))
    finally:
        manager.config_mcp_servers, manager.registry = config, registry
        proxy_server.prisma_client, proxy_server.user_api_key_cache = client, cache
