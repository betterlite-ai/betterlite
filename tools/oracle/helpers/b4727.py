import asyncio
import io
from contextlib import redirect_stdout
from typing import Final, Protocol, TypedDict, cast

from litellm.proxy._experimental.mcp_server import operations, rest_endpoints
from litellm.proxy._experimental.mcp_server.rest_endpoints import list_tool_rest_api  # pyright: ignore[reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L935-L948
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool
from pydantic import JsonValue as Json
from pydantic import TypeAdapter
from starlette.requests import Request
from starlette.types import Scope


class ToolResponse(TypedDict):
    name: str
    title: str | None
    description: str | None
    inputSchema: dict[str, Json]
    execution: dict[str, Json] | None
    outputSchema: dict[str, Json] | None
    icons: list[Json] | None
    annotations: dict[str, Json] | None
    _meta: dict[str, Json] | None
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


class StubManager:
    def __init__(self, server: MCPServer, tools: list[Tool]) -> None:
        self.server = server
        self.tools = tools

    async def get_allowed_mcp_servers(self, user_api_key_auth: UserAPIKeyAuth) -> list[str]:
        del user_api_key_auth
        return [self.server.server_id]

    def filter_server_ids_by_ip_with_info(  # ast-grep-ignore: no-long-names  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L1020-L1032
        self, server_ids: list[str], client_ip: str | None
    ) -> tuple[list[str], int]:
        del client_ip
        return server_ids, 0

    def get_mcp_server_by_id(self, server_id: str) -> MCPServer | None:
        if server_id != self.server.server_id:
            return None
        return self.server

    async def _get_tools_from_server(self, **kwargs: Json) -> list[Tool]:
        del kwargs
        return self.tools


def run(input_value: Input) -> list[ToolResponse]:
    server = SERVER.validate_python(input_value["server"])
    tools = TOOLS.validate_python(input_value["tools"])
    manager = StubManager(server, tools)
    setattr(rest_endpoints, "global_mcp_server_manager", manager)  # ast-grep-ignore: no-reflection  # noqa: B010  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L1020-L1032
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
