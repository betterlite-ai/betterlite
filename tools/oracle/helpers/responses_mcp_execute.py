import asyncio
from typing import Final, TypedDict, TypeVar

from fastapi import HTTPException
from litellm.proxy._experimental.mcp_server import mcp_server_manager
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.responses.mcp.litellm_proxy_mcp_handler import LiteLLM_Proxy_MCP_Handler
from mcp.types import CallToolResult
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

# The manager accepts arbitrary argument values; validate JSON before recording effects.
Argument = TypeVar("Argument")


class Input(TypedDict):
    tool_server_map: dict[str, str]
    tool_calls: list[dict[str, JsonValue]]
    response: dict[str, JsonValue]
    status: int | None


class Effect(TypedDict):
    server_name: str
    name: str
    arguments: dict[str, JsonValue]


class ToolResult(TypedDict):
    tool_call_id: str | None
    name: str | None
    result: str


class Output(TypedDict):
    effects: list[Effect]
    tool_results: list[ToolResult]


class Script(MCPServerManager):
    def __init__(self, spec: Input) -> None:
        super().__init__()
        self.spec: Final = spec
        self.effects: list[Effect] = []

    @override
    async def call_tool(
        self,
        server_name: str,
        name: str,
        arguments: dict[str, Argument],
        *_args: Argument,
        **_kwargs: Argument,
    ) -> CallToolResult:
        self.effects.append(
            Effect(
                server_name=server_name,
                name=name,
                arguments=TypeAdapter(dict[str, JsonValue]).validate_python(arguments),
            ),
        )
        status = self.spec["status"]
        if status is not None:
            raise HTTPException(status_code=status, detail="scripted rejection")
        return TypeAdapter(CallToolResult).validate_python(self.spec["response"])


async def execute(spec: Input, script: Script) -> Output:
    results = await LiteLLM_Proxy_MCP_Handler._execute_tool_calls(  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L687
        tool_server_map=spec["tool_server_map"],
        tool_calls=spec["tool_calls"],
        user_api_key_auth=None,
        litellm_call_id="oracle-call",
    )
    views = [
        ToolResult(
            tool_call_id=result["tool_call_id"],
            name=result["name"],
            result=(
                "failure"
                if spec["status"] is not None and result["result"].startswith("Tool call failed:")
                else result["result"]
            ),
        )
        for result in results
    ]
    return Output(effects=script.effects, tool_results=views)


def run(input_value: Input) -> Output:
    script = Script(input_value)
    previous = mcp_server_manager.global_mcp_server_manager
    mcp_server_manager.global_mcp_server_manager = script
    try:
        return asyncio.run(execute(input_value, script))
    finally:
        mcp_server_manager.global_mcp_server_manager = previous
