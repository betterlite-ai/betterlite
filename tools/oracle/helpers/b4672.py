import asyncio
from typing import Literal, TypedDict

from litellm.models.object_permission import LiteLLM_ObjectPermissionTable
from litellm.proxy._experimental.mcp_server.auth.user_api_key_auth_mcp import MCPRequestHandler
from litellm.proxy._experimental.mcp_server.ui_session_utils import granted_toolset_ids
from litellm.proxy._types import UserAPIKeyAuth


class Tool(TypedDict):
    function: Literal["tool"]
    name: str
    allowed: list[str] | None


class Server(TypedDict):
    function: Literal["server"]
    name: str
    allowed: list[str]


class Permission(TypedDict):
    object_permission_id: str
    mcp_servers: list[str] | None
    mcp_toolsets: list[str] | None
    mcp_tool_permissions: dict[str, list[str]] | None
    mcp_access_groups: list[str] | None


class Restricts(TypedDict):
    function: Literal["restricts"]
    permission: Permission | None


class Probe:
    def __init__(self, permission: Permission | None) -> None:
        self.permission: LiteLLM_ObjectPermissionTable | None = (
            None if permission is None else LiteLLM_ObjectPermissionTable(**permission)
        )
        self.sentinel: str = "inherited"
        if self.permission is not None and self.permission.mcp_toolsets is not None:
            while self.sentinel in self.permission.mcp_toolsets:
                self.sentinel += "_"

    async def team(self, _auth: UserAPIKeyAuth) -> LiteLLM_ObjectPermissionTable:
        return LiteLLM_ObjectPermissionTable(
            object_permission_id="team", mcp_toolsets=[self.sentinel]
        )

    async def restricts(self) -> bool:
        auth = UserAPIKeyAuth(team_id="team", object_permission=self.permission)
        grants = await granted_toolset_ids(
            auth,
            team_object_permission=self.team,
            require_key_access=False,
        )
        return self.sentinel not in grants


def run(value: Tool | Server | Restricts) -> bool:
    if value["function"] == "tool":
        return MCPRequestHandler.tool_is_granted(value["name"], value["allowed"])
    if value["function"] == "server":
        return MCPRequestHandler.is_tool_allowed(value["allowed"], value["name"])
    return asyncio.run(Probe(value["permission"]).restricts())
