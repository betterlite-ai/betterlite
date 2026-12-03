import asyncio
from typing import Final, Literal, NotRequired, TypedDict

from litellm.models.object_permission import LiteLLM_ObjectPermissionTable
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
SERVERS: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)


class ServerSpec(TypedDict):
    server_id: str
    name: str
    alias: NotRequired[str]
    server_name: NotRequired[str]
    spec_path: NotRequired[str]
    allowed_tools: NotRequired[list[str]]
    disallowed_tools: NotRequired[list[str]]
    pinned_tools: NotRequired[list[str]]
    allowed_params: NotRequired[dict[str, list[str]]]


class Scenario(TypedDict):
    server: ServerSpec
    tool_name: str
    arguments: NotRequired[dict[str, object]]  # ast-grep-ignore
    auth: NotRequired[bool]
    granted_tools: NotRequired[list[str] | None]


class Input(TypedDict):
    scenarios: list[Scenario]


class ServerRecord(TypedDict):
    server_id: str
    name: str
    transport: Literal["http"]
    alias: str | None
    server_name: str | None
    spec_path: str | None
    allowed_tools: list[str] | None
    disallowed_tools: list[str] | None
    pinned_tools: dict[str, dict[str, JsonValue]] | None
    allowed_params: dict[str, list[str]] | None


def pinned_tool_records(spec: ServerSpec) -> dict[str, dict[str, JsonValue]] | None:
    names = spec.get("pinned_tools")
    if names is None:
        return None
    pinned: dict[str, dict[str, JsonValue]] = {}
    for name in names:
        pinned[name] = {}
    return pinned


def build_server(spec: ServerSpec) -> MCPServer:
    record = ServerRecord(
        server_id=spec["server_id"],
        name=spec["name"],
        transport="http",
        alias=spec.get("alias"),
        server_name=spec.get("server_name"),
        spec_path=spec.get("spec_path"),
        allowed_tools=spec.get("allowed_tools"),
        disallowed_tools=spec.get("disallowed_tools"),
        pinned_tools=pinned_tool_records(spec),
        allowed_params=spec.get("allowed_params"),
    )
    return SERVERS.validate_python(record)


def build_auth(scenario: Scenario) -> UserAPIKeyAuth | None:
    if not scenario.get("auth"):
        return None
    granted = scenario.get("granted_tools")
    permissions: dict[str, list[str]] | None = None
    if granted is not None:
        permissions = {scenario["server"]["server_id"]: granted}
    return UserAPIKeyAuth(
        object_permission=LiteLLM_ObjectPermissionTable(
            object_permission_id="perm-b8464", mcp_tool_permissions=permissions
        )
    )


async def evaluate(scenario: Scenario) -> dict[str, JsonValue]:
    manager = MCPServerManager.__new__(MCPServerManager)
    server = build_server(scenario["server"])
    arguments = scenario.get("arguments")
    if arguments is None:
        arguments = {}
    try:
        response: JsonValue = await manager.pre_call_tool_check(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L5793-L5804
            name=scenario["tool_name"],
            arguments=arguments,
            server_name=server.name,
            user_api_key_auth=build_auth(scenario),
            proxy_logging_obj=None,
            server=server,
        )
    except HTTPException as error:
        status = error.status_code
        detail = JSON.validate_python(error.detail)
        return {"ok": False, "status": status, "detail": detail}
    else:
        return {"ok": True, "result": response}


def run(input_value: Input) -> JsonValue:
    answers: list[JsonValue] = [
        asyncio.run(evaluate(scenario)) for scenario in input_value["scenarios"]
    ]
    return JSON.validate_python(answers)
