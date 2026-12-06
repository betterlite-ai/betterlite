import asyncio
from collections.abc import Callable
from datetime import UTC, datetime
from typing import ClassVar, Final, Literal, TypedDict, TypeVar

from litellm.proxy._experimental.mcp_server import operations
from litellm.proxy._experimental.mcp_server.exceptions import MCPUpstreamAuthError
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    MCPServerManager,
    global_mcp_server_manager,
)
from litellm.proxy._experimental.mcp_server.tool_registry import global_mcp_tool_registry
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from litellm.types.mcp_server.tool_registry import MCPTool
from mcp.types import (
    AudioContent,
    CallToolResult,
    EmbeddedResource,
    ImageContent,
    InputRequiredResult,
    ResourceLink,
    TextContent,
)
from pydantic import BaseModel, JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

Argument = TypeVar("Argument")
SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)
START: Final = datetime(2026, 1, 1, tzinfo=UTC)


class Server(TypedDict):
    server_id: str
    name: str
    transport: Literal["http"]
    auth_type: str


class UpstreamAuth(TypedDict):
    status: int
    www_authenticate: str | None
    server_name: str


class Input(TypedDict):
    name: str
    allowed: list[Server]
    servers: list[Server]
    owners: dict[str, str]
    requested_server_id: str | None
    local: Literal["text", "upstream_auth"] | None
    upstream_auth: UpstreamAuth | None


# the route exception's typed fields, since HTTPException.detail carries Any
class Rejection(BaseModel):
    status_code: int
    detail: str | dict[str, JsonValue]


class Script(MCPServerManager):
    upstream_auth: ClassVar[UpstreamAuth | None] = None

    @override
    async def call_tool(
        self,
        server_name: str,
        name: str,
        arguments: dict[str, Argument],
        *_args: Argument,
        **_kwargs: Argument,
    ) -> CallToolResult:
        auth = self.upstream_auth
        if auth is not None:
            raise MCPUpstreamAuthError(
                status_code=auth["status"],
                www_authenticate=auth["www_authenticate"],
                server_name=auth["server_name"],
            )
        text = f"managed/{server_name}/{name}/{len(arguments)}"
        return CallToolResult(content=[TextContent(type="text", text=text)], is_error=False)


class TextHandler:
    def __call__(self) -> str:
        return "managed"


class AuthHandler:
    auth: UpstreamAuth

    def __init__(self, auth: UpstreamAuth) -> None:
        self.auth = auth

    def __call__(self) -> str:
        raise MCPUpstreamAuthError(
            status_code=self.auth["status"],
            www_authenticate=self.auth["www_authenticate"],
            server_name=self.auth["server_name"],
        )


async def answer(input_value: Input) -> dict[str, JsonValue]:
    configured = [SERVER.validate_python(item) for item in input_value["servers"]]
    manager = global_mcp_server_manager
    saved_class = manager.__class__
    saved_config = manager.config_mcp_servers
    saved_registry = manager.registry
    saved_mapping = manager.tool_name_to_mcp_server_name_mapping
    saved_tools = global_mcp_tool_registry.tools
    Script.upstream_auth = input_value["upstream_auth"]
    manager.__class__ = Script
    manager.config_mcp_servers = {server.server_id: server for server in configured}
    manager.registry = {}
    manager.tool_name_to_mcp_server_name_mapping = dict(input_value["owners"])
    global_mcp_tool_registry.tools = {}
    try:
        register_local(input_value)
        return await execute_answer(input_value)
    finally:
        manager.__class__ = saved_class
        manager.config_mcp_servers = saved_config
        manager.registry = saved_registry
        manager.tool_name_to_mcp_server_name_mapping = saved_mapping
        global_mcp_tool_registry.tools = saved_tools


def register_local(input_value: Input) -> None:
    local = input_value["local"]
    if local is None:
        return
    handler: Callable[[], str]
    if local == "upstream_auth":
        auth = input_value["upstream_auth"]
        if auth is None:
            raise ValueError("an upstream_auth local case needs an upstream_auth input")
        handler = AuthHandler(auth)
    else:
        handler = TextHandler()
    schema: dict[str, JsonValue] = {}
    global_mcp_tool_registry.tools[input_value["name"]] = MCPTool(
        name=input_value["name"],
        description="",
        input_schema=schema,
        handler=handler,
    )


async def execute_answer(input_value: Input) -> dict[str, JsonValue]:
    try:
        result = await operations.execute_mcp_tool(
            name=input_value["name"],
            arguments={},
            allowed_mcp_servers=[SERVER.validate_python(item) for item in input_value["allowed"]],
            start_time=START,
            requested_server_id=input_value["requested_server_id"],
        )
    except HTTPException as error:
        rejection = Rejection.model_validate(error, from_attributes=True)
        return {
            "outcome": "http",
            "status": rejection.status_code,
            "detail": rejection.detail,
        }
    except MCPUpstreamAuthError as error:
        return {
            "outcome": "upstream_auth",
            "status": error.status_code,
            "www_authenticate": error.www_authenticate,
            "server_name": error.server_name,
        }
    return complete_answer(result)


def complete_answer(result: CallToolResult | InputRequiredResult) -> dict[str, JsonValue]:
    match result:
        case CallToolResult():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/operations.py#L1822
            return {"outcome": "complete", "text": first_text(result), "is_error": result.is_error}
        case InputRequiredResult():
            return {"outcome": "input_required"}


def first_text(result: CallToolResult) -> str | None:
    for block in result.content:
        match block:
            case TextContent(text=text):
                return text
            case ImageContent() | AudioContent() | ResourceLink() | EmbeddedResource():
                continue
    return None


def run(input_value: Input) -> JsonValue:
    result = asyncio.run(answer(input_value))
    return {"answer": result}
