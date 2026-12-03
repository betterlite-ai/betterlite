from typing import Final, Protocol, TypedDict, cast

import litellm
from litellm.proxy._experimental.mcp_server import operations
from litellm.proxy._experimental.mcp_server.rest_endpoints import _create_tool_response_objects  # pyright: ignore[reportPrivateUsage, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L558-L578
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool
from pydantic import JsonValue as Json
from pydantic import TypeAdapter


class Builder(Protocol):
    def __call__(
        self, tools: list[Tool], server: MCPServer
    ) -> list[operations.ListMCPToolsRestAPIResponseObject]: ...


class Input(TypedDict):
    server: dict[str, Json]
    tools: list[dict[str, Json]]


BUILD: Builder = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L558-L578
    Builder, _create_tool_response_objects
)
SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)


def run(input_value: Input) -> list[dict[str, Json]]:
    _ = litellm.__name__
    server = SERVER.validate_python(input_value["server"])
    tools = TypeAdapter(list[Tool]).validate_python(input_value["tools"])
    dumped = [item.model_dump_json(by_alias=True) for item in BUILD(tools, server)]
    return TypeAdapter(list[dict[str, Json]]).validate_json("[" + ",".join(dumped) + "]")
