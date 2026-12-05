import asyncio
import json
from typing import ClassVar, Literal, Never, NotRequired, TypedDict

from fastapi import HTTPException
from litellm.experimental_mcp_client.client import MCPClient
from litellm.proxy._experimental.mcp_server import mcp_server_manager as manager
from litellm.proxy._experimental.mcp_server import rest_endpoints
from litellm.proxy._experimental.mcp_server.exceptions import (
    MCPServerListError,
    MCPUpstreamAuthError,
)
from litellm.proxy._experimental.mcp_server.faults.list_outcomes import (
    ServerListFault,
    raise_classified_list_failure,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool
from pydantic import JsonValue, TypeAdapter
from starlette.requests import Request
from typing_extensions import override


class Server(TypedDict):
    server_id: str
    name: str
    transport: Literal["http"]
    url: str
    alias: NotRequired[str]
    server_name: NotRequired[str]
    short_prefix: NotRequired[str]
    dcr_bridge: NotRequired[bool]
    auth_type: NotRequired[str]


class Input(TypedDict):
    kind: Literal[
        "names",
        "http",
        "auth",
        "timeout",
        "connection",
        "other",
        "credential",
        "signer",
        "discovery",
    ]
    server: Server
    add_prefix: bool
    status: int
    challenge: str | None
    header: str


class Scenario:
    value: ClassVar[Input]


class Probe(MCPClient):
    @override
    async def list_tools(self, raise_on_error: bool = False) -> list[Tool]:
        if not raise_on_error:
            raise ValueError("listing must propagate errors")
        value = Scenario.value
        if value["kind"] == "timeout":
            raise TimeoutError
        if value["kind"] == "connection":
            raise ConnectionError
        if value["kind"] in {"other", "http", "auth", "credential", "signer", "discovery"}:
            raise RuntimeError("upstream failure")
        return [TypeAdapter(Tool).validate_json('{"name":"search","inputSchema":{}}')]


def classify(
    exc: BaseException,
    server_name: str,
    suppress_challenge: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/faults/list_outcomes.py#L96-L100
) -> Never:
    value = Scenario.value
    if value["kind"] == "auth":
        raise MCPUpstreamAuthError(value["status"], value["challenge"], "original")
    if value["kind"] in {"http", "credential", "signer", "discovery"}:
        challenge = value["challenge"]
        headers = {} if challenge is None else {value["header"]: challenge}
        raise HTTPException(value["status"], headers=headers)
    raise_classified_list_failure(exc, server_name, suppress_challenge)


class Fault(TypedDict):
    tag: str
    status_code: int | None


class Auth(TypedDict):
    type: Literal["upstream_auth"]
    status_code: int
    www_authenticate: str | None
    server_name: str


class Failed(TypedDict):
    type: Literal["server_list"]
    fault: Fault
    server_name: str


class Output(TypedDict):
    names: list[str]
    owners: dict[str, str]
    error: Auth | Failed | None


async def evaluate(value: Input, instance: manager.MCPServerManager, server: MCPServer) -> Output:
    names: list[str] = []
    error: Auth | Failed | None = None
    try:
        if value["kind"] == "names" and value["add_prefix"]:
            tools = await instance.get_tools_for_server(server.server_id)
            names = [tool.name for tool in tools]
        else:
            scope: dict[str, str | list[tuple[bytes, bytes]] | tuple[str, int]] = {
                "type": "http", "headers": [], "path": "/mcp", "client": ("127.0.0.1", 1),
            }
            request = Request(scope)
            catalog = await rest_endpoints.fetch_pinnable_tool_catalog(
                server, request, UserAPIKeyAuth()
            )
            names = list(catalog)
    except MCPUpstreamAuthError as denied:
        error = Auth(
            type="upstream_auth",
            status_code=denied.status_code,
            www_authenticate=denied.www_authenticate,
            server_name=denied.server_name,
        )
    except MCPServerListError as failed:
        fault = TypeAdapter(ServerListFault).validate_python(failed.fault)
        error = Failed(
            type="server_list",
            fault=TypeAdapter(Fault).validate_json(fault.model_dump_json()),
            server_name=failed.server_name,
        )
    return Output(names=names, owners=instance.tool_name_to_mcp_server_name_mapping, error=error)


def run(value: Input) -> JsonValue:
    server = TypeAdapter(MCPServer).validate_python(value["server"])
    instance = manager.MCPServerManager()
    instance.config_mcp_servers[server.server_id] = server
    Scenario.value = value
    saved_client = manager.MCPClient  # type: ignore[attr-defined, misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L66
    saved_manager = rest_endpoints.global_mcp_server_manager  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L226
    saved_classify = manager.raise_classified_list_failure  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L87
    manager.raise_classified_list_failure = classify  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L87
    manager.MCPClient = Probe  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L66
    rest_endpoints.global_mcp_server_manager = instance  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L226
    try:
        output = asyncio.run(evaluate(value, instance, server))
    finally:
        manager.raise_classified_list_failure = saved_classify  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L87
        manager.MCPClient = saved_client  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L66
        rest_endpoints.global_mcp_server_manager = saved_manager  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/rest_endpoints.py#L226
    return TypeAdapter(JsonValue).validate_json(json.dumps(output))
