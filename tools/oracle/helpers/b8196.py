import asyncio
import json
from datetime import UTC, datetime
from typing import Literal, NotRequired, TypedDict

from httpx import ASGITransport, AsyncClient
from httpx_sse import aconnect_sse
from litellm.proxy._experimental.mcp_server import operations
from litellm.proxy._experimental.mcp_server.byok_credential_cache import cache_byok_credential
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._experimental.mcp_server.server import app
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import GetPromptResult
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override


class Server(TypedDict):
    server_id: str
    name: str
    transport: Literal["http"]
    alias: NotRequired[str]
    auth_type: str
    extra_headers: NotRequired[list[str]]
    oauth2_flow: NotRequired[str]
    delegate_auth_to_upstream: NotRequired[bool]
    is_byok: NotRequired[bool]
    instructions: NotRequired[str]
    spec_path: NotRequired[str]


class Input(TypedDict):
    operation: Literal["headers", "byok", "initialize"]
    server: Server
    servers: list[Server]
    per_server: dict[str, dict[str, str]] | None
    fallback: str | None
    oauth: dict[str, str] | None
    raw: dict[str, str] | None
    credential: str | None
    user: str | None


class Capture(MCPServerManager):
    @override
    def server_exposes_tool(self, server: MCPServer, tool_name: str) -> bool:
        return tool_name == "probe"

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
        return GetPromptResult(
            description=json.dumps({"auth": mcp_auth_header, "extra": extra_headers}),
            messages=[],
        )


async def answer(input_value: Input) -> JsonValue:
    server = TypeAdapter(MCPServer).validate_python(input_value["server"])
    server.allow_all_keys = True
    manager = Capture()
    configured = [TypeAdapter(MCPServer).validate_python(item) for item in input_value["servers"]]
    for item in configured:
        item.allow_all_keys = True
    manager.config_mcp_servers = {item.server_id: item for item in configured}
    if input_value["operation"] != "initialize":
        manager.config_mcp_servers = {server.server_id: server}
    old_manager = operations.global_mcp_server_manager
    operations.global_mcp_server_manager = manager
    try:
        if input_value["operation"] == "initialize":
            return await initialize_answer(input_value["fallback"])
        if input_value["operation"] == "byok":
            return await byok_answer(input_value, server)
        result = await operations.mcp_get_prompt(
            name=f"{server.name}-probe",
            mcp_auth_header=input_value["fallback"],
            mcp_server_auth_headers=input_value["per_server"],
            oauth2_headers=input_value["oauth"],
            raw_headers=input_value["raw"],
        )
        if result.description is None:
            raise ValueError("Header probe returned no capture")
        return TypeAdapter(JsonValue).validate_json(result.description)
    finally:
        operations.global_mcp_server_manager = old_manager


async def byok_answer(input_value: Input, server: MCPServer) -> JsonValue:
    server.spec_path = "oracle-fixture"
    server.disallowed_tools = ["probe"]
    user = input_value["user"]
    if user is not None:
        cache_byok_credential(user, server.server_id, input_value["credential"])
    try:
        await operations.execute_mcp_tool(
            name="probe",
            arguments={},
            allowed_mcp_servers=[server],
            start_time=datetime(2026, 1, 1, tzinfo=UTC),
            user_api_key_auth=UserAPIKeyAuth(user_id=user),
            mcp_auth_header="probe-credential",
            requested_server_id=server.server_id,
        )
    except HTTPException as error:
        return {"status": error.status_code}
    return {"status": 200}


def run(input_value: Input) -> JsonValue:
    result = asyncio.run(answer(input_value))
    return {"answer": result}


class InitResult(TypedDict):
    instructions: NotRequired[str]


class InitResponse(TypedDict):
    result: InitResult


async def initialize_answer(api_key: str | None) -> JsonValue:
    headers = {"Accept": "application/json, text/event-stream"}
    if api_key is not None:
        headers["x-litellm-api-key"] = api_key
    async with AsyncClient(transport=ASGITransport(app=app)) as client:
        async with aconnect_sse(
            client,
            "POST",
            "http://oracle/mcp",
            headers=headers,
            json={
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "oracle", "version": "1"},
                },
            },
        ) as stream:
            if stream.response.status_code != 200:
                return {"status": stream.response.status_code}
            async for event in stream.aiter_sse():
                response = TypeAdapter(InitResponse).validate_json(event.data)
                return {"instructions": response["result"].get("instructions")}
    return {"instructions": None}
