import asyncio
from collections.abc import Generator
from contextlib import contextmanager
from typing import Final, Literal, NotRequired, TypedDict

from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    global_mcp_server_manager,
)
from litellm.proxy._experimental.mcp_server.operations import (
    apply_display_name_overrides,
    filter_tools_by_allowed_tools,
    mcp_get_prompt,
    raise_denied_scoped_mcp_access,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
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


class ToolSpec(TypedDict):
    name: str
    inputSchema: dict[str, JsonValue]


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


class ProbeReachedError(Exception):
    pass


class ProbeHeaders(dict[str, str]):
    @override
    def __len__(self) -> int:
        # Stop header preparation after server selection, before it can connect upstream.
        raise ProbeReachedError


@contextmanager
def installed(servers: list[MCPServer], allowed_ids: list[str]) -> Generator[None, None, None]:
    for server in servers:
        server.allow_all_keys = server.server_id in allowed_ids
        server.extra_headers = ["x-oracle-probe"]
    previous_config = global_mcp_server_manager.config_mcp_servers
    previous_registry = global_mcp_server_manager.registry
    global_mcp_server_manager.config_mcp_servers = {
        server.server_id: server for server in servers
    }
    global_mcp_server_manager.registry = {}
    try:
        yield
    finally:
        global_mcp_server_manager.config_mcp_servers = previous_config
        global_mcp_server_manager.registry = previous_registry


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
                    raw_headers=ProbeHeaders(),
                )
            except HTTPException as error:
                statuses.append(error.status_code)
            except ProbeReachedError:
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
                TOOL.validate_python(ToolSpec(name=name, inputSchema={}))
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
