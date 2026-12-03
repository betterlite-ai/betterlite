import asyncio
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Final, Literal, NotRequired, TypedDict

from fastapi import HTTPException
from litellm.proxy._experimental.mcp_server import mcp_server_manager, operations
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._experimental.mcp_server.operations import (
    apply_display_name_overrides,
    filter_tools_by_allowed_tools,
    mcp_get_prompt,
    raise_denied_scoped_mcp_access,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import GetPromptResult, Tool
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override


class ServerSpec(TypedDict):
    server_id: str
    name: str
    transport: Literal["http"]
    alias: NotRequired[str | None]
    server_name: NotRequired[str | None]
    short_prefix: NotRequired[str | None]
    access_groups: NotRequired[list[str] | None]
    allowed_tools: NotRequired[list[str] | None]
    disallowed_tools: NotRequired[list[str] | None]
    tool_name_to_display_name: NotRequired[dict[str, str] | None]
    spec_path: NotRequired[str | None]
    mcp_info: NotRequired[dict[str, bool]]
    available_on_public_internet: NotRequired[bool]


class ToolsCall(TypedDict):
    function: Literal["filter", "display"]
    server: ServerSpec
    tools: list[str]


class ScopeCall(TypedDict):
    function: Literal["scope"]
    servers: list[ServerSpec]
    allowed_ids: list[str]
    requested: list[str] | None
    client_ip: str | None


class DenialCall(TypedDict):
    function: Literal["denial"]
    servers: list[ServerSpec]
    allowed_ids: list[str]
    requested: list[str]
    client_ip: str | None
    agent_id: str | None


Call = ToolsCall | ScopeCall | DenialCall


class Input(TypedDict):
    calls: list[Call]


SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)
TOOL: Final[TypeAdapter[Tool]] = TypeAdapter(Tool)


class FixtureManager(MCPServerManager):
    @override
    async def get_prompt_from_server(
        self,
        server: MCPServer,
        user_api_key_auth: UserAPIKeyAuth | None,
        prompt_name: str,
        arguments: dict[str, str] | None = None,
        mcp_auth_header: str | dict[str, str] | None = None,
        extra_headers: dict[str, str] | None = None,
        raw_headers: dict[str, str] | None = None,
        client_ip: str | None = None,
    ) -> GetPromptResult:
        return GetPromptResult(messages=[])


@contextmanager
def installed(servers: list[MCPServer], allowed_ids: list[str]) -> Iterator[None]:
    manager = FixtureManager()
    for server in servers:
        server.allow_all_keys = server.server_id in allowed_ids
    manager.config_mcp_servers = {server.server_id: server for server in servers}
    previous_ops = operations.global_mcp_server_manager
    previous_registry = mcp_server_manager.global_mcp_server_manager
    operations.global_mcp_server_manager = manager
    mcp_server_manager.global_mcp_server_manager = manager
    try:
        yield
    finally:
        operations.global_mcp_server_manager = previous_ops
        mcp_server_manager.global_mcp_server_manager = previous_registry


async def scope_answer(call: ScopeCall) -> JsonValue:
    servers = [SERVER.validate_python(spec) for spec in call["servers"]]
    allowed: list[JsonValue] = []
    statuses: list[JsonValue] = []
    with installed(servers, call["allowed_ids"]):
        for server in servers:
            try:
                await mcp_get_prompt(
                    name=f"{server.name}-probe",
                    mcp_servers=call["requested"],
                    client_ip=call["client_ip"],
                )
            except HTTPException as error:
                statuses.append(error.status_code)
            else:
                allowed.append(server.server_id)
                statuses.append(200)
    return {"allowed": allowed, "statuses": statuses}


async def denial_answer(call: DenialCall) -> JsonValue:
    servers = [SERVER.validate_python(spec) for spec in call["servers"]]
    auth = UserAPIKeyAuth(agent_id=call["agent_id"])
    with installed(servers, call["allowed_ids"]):
        try:
            await raise_denied_scoped_mcp_access(call["requested"], auth, call["client_ip"])
        except HTTPException as error:
            return {"status": error.status_code}
    return {"status": 200}


def answer(call: Call) -> JsonValue:
    match call["function"]:
        case "scope":
            return asyncio.run(scope_answer(call))
        case "denial":
            return asyncio.run(denial_answer(call))
        case "filter" | "display":
            server = SERVER.validate_python(call["server"])
            tools = [
                TOOL.validate_python({"name": name, "inputSchema": {}})
                for name in call["tools"]
            ]
            result = (
                filter_tools_by_allowed_tools(tools, server)
                if call["function"] == "filter"
                else apply_display_name_overrides(tools, server)
            )
            names: list[JsonValue] = [tool.name for tool in result]
            return {"tools": names}


def run(input_value: Input) -> JsonValue:
    answers: list[JsonValue] = [answer(call) for call in input_value["calls"]]
    return {"answers": answers}
