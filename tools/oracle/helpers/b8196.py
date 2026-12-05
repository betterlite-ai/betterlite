import asyncio
import json
from datetime import UTC, datetime
from http import HTTPStatus
from typing import Literal, NotRequired, TypedDict

from httpx import ASGITransport, AsyncClient
from httpx_sse import EventSource
from litellm.proxy._experimental.mcp_server import operations
from litellm.proxy._experimental.mcp_server.byok_credential_cache import cache_byok_credential
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    MCPServerManager,
    global_mcp_server_manager,
)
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


class CapturedHeaders(TypedDict):
    auth: str | dict[str, str] | None
    extra: dict[str, str] | None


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
            description=json.dumps(CapturedHeaders(auth=mcp_auth_header, extra=extra_headers)),
            messages=[],
        )


async def answer(input_value: Input) -> JsonValue:
    server = TypeAdapter(MCPServer).validate_python(input_value["server"])
    server.allow_all_keys = True
    manager = global_mcp_server_manager
    previous_class = manager.__class__
    previous_config = manager.config_mcp_servers
    previous_registry = manager.registry
    manager.__class__ = Capture
    manager.registry = {}
    configured = [TypeAdapter(MCPServer).validate_python(item) for item in input_value["servers"]]
    for item in configured:
        item.allow_all_keys = True
    manager.config_mcp_servers = {item.server_id: item for item in configured}
    if input_value["operation"] != "initialize":
        manager.config_mcp_servers = {server.server_id: server}
    try:
        if input_value["operation"] == "initialize":
            return await initialize_answer(input_value["fallback"], input_value["servers"])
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
        manager.__class__ = previous_class
        manager.config_mcp_servers = previous_config
        manager.registry = previous_registry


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


class InitParams(TypedDict):
    protocolVersion: str
    capabilities: dict[str, JsonValue]
    clientInfo: dict[str, str]


class InitCall(TypedDict):
    jsonrpc: str
    id: int
    method: str
    params: InitParams


async def initialize_answer(api_key: str | None, servers: list[Server]) -> JsonValue:
    headers = {"Accept": "application/json, text/event-stream"}
    if api_key is not None:
        headers["x-litellm-api-key"] = api_key
    if servers:
        headers["x-mcp-servers"] = ",".join(server["server_id"] for server in servers)
    payload = InitCall(
        jsonrpc="2.0",
        id=1,
        method="initialize",
        params=InitParams(
            protocolVersion="2025-03-26",
            capabilities={},
            clientInfo={"name": "oracle", "version": "1"},
        ),
    )
    async with (
        AsyncClient(transport=ASGITransport(app=app)) as client,
        client.stream("POST", "http://oracle/mcp", headers=headers, json=payload) as response,
    ):
        if response.status_code != HTTPStatus.OK:
            return {"status": response.status_code}
        async for event in EventSource(response).aiter_sse():
            initialized = TypeAdapter(InitResponse).validate_json(event.data)
            return {"instructions": initialized["result"].get("instructions")}
    return {"instructions": None}
