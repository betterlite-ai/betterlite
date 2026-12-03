import asyncio
import io
from collections.abc import Iterable
from contextlib import redirect_stdout
from typing import Final, Protocol, TypedDict, cast

from litellm.proxy._experimental.mcp_server import operations, rest_endpoints
from litellm.proxy._experimental.mcp_server.auth.user_api_key_auth_mcp import MCPServerAccess
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._experimental.mcp_server.rest_endpoints import list_tool_rest_api  # pyright: ignore[reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L935-L948
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.utils import ProxyLogging
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool
from pydantic import JsonValue as Json
from pydantic import TypeAdapter
from starlette.requests import Request
from starlette.types import Scope
from typing_extensions import override


class ToolResponse(TypedDict):
    name: str
    title: None
    description: str | None
    inputSchema: dict[str, Json]
    execution: None
    outputSchema: None
    icons: None
    annotations: None
    _meta: None
    mcp_info: dict[str, Json]


class Answer(TypedDict):
    tools: list[operations.ListMCPToolsRestAPIResponseObject]
    error: str | None
    message: str


class Endpoint(Protocol):
    async def __call__(  # noqa: PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L935-L948
        self, *, request: Request, server_id: str | None, mcp_server_name: str | None,
        toolset_name: str | None, include_disabled_tools: bool, user_api_key_dict: UserAPIKeyAuth,
    ) -> Answer: ...


class Input(TypedDict):
    server: dict[str, Json]
    tools: list[dict[str, Json]]


ENDPOINT: Final[Endpoint] = cast(Endpoint, list_tool_rest_api)  # pyright: ignore[reportAny, reportArgumentType, reportUnknownArgumentType, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L935-L948
SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)
TOOLS: Final[TypeAdapter[list[Tool]]] = TypeAdapter(list[Tool])
RESPONSE: Final[TypeAdapter[list[ToolResponse]]] = TypeAdapter(list[ToolResponse])


class StubManager(MCPServerManager):
    def __init__(self, server: MCPServer, tools: list[Tool]) -> None:
        self.registry = {server.server_id: server}
        self.config_mcp_servers = {}
        self.tools = tools

    @override
    async def get_allowed_mcp_servers(
        self, user_api_key_auth: UserAPIKeyAuth | None = None, *,
        access: MCPServerAccess | None = None,
        general_settings: Iterable[str] | None = None,
    ) -> list[str]:
        del user_api_key_auth, access, general_settings
        return list(self.registry)

    @override
    async def _get_tools_from_server(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L4426-L4437
        self, server: MCPServer, mcp_auth_header: str | dict[str, str] | None = None,
        extra_headers: dict[str, str] | None = None, add_prefix: bool = True,
        raw_headers: dict[str, str] | None = None,
        user_api_key_auth: UserAPIKeyAuth | None = None,
        oauth2_headers: dict[str, str] | None = None, client_ip: str | None = None,
        proxy_logging_obj: ProxyLogging | None = None,
    ) -> list[Tool]:
        del server, mcp_auth_header, extra_headers, add_prefix, raw_headers
        del user_api_key_auth, oauth2_headers, client_ip, proxy_logging_obj
        return self.tools


def run(input_value: Input) -> list[ToolResponse]:
    server = SERVER.validate_python(input_value["server"])
    tools = TOOLS.validate_python(input_value["tools"])
    rest_endpoints.global_mcp_server_manager = StubManager(server, tools)  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L1020-L1032
    scope: Scope = {
        "type": "http", "method": "GET", "path": "/mcp-rest/tools/list",
        "headers": list[tuple[bytes, bytes]](), "query_string": b"",
    }
    with redirect_stdout(io.StringIO()):
        call = ENDPOINT(
            request=Request(scope=scope), server_id=server.server_id, mcp_server_name=None,
            toolset_name=None, include_disabled_tools=False, user_api_key_dict=UserAPIKeyAuth(),
        )
        answer = asyncio.run(call)
    dumped = [item.model_dump_json(by_alias=True) for item in answer["tools"]]
    return RESPONSE.validate_json("[" + ",".join(dumped) + "]")
