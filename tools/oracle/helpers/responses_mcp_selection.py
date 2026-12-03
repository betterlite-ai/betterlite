import asyncio
import logging
import os
import sys
from collections.abc import Collection
from types import ModuleType
from typing import Final, NotRequired, TypedDict, cast

import litellm
from litellm.proxy._experimental.mcp_server import utils as mcp_utils
from litellm.proxy._experimental.mcp_server.mcp_server_manager import global_mcp_server_manager
from litellm.proxy._types import LiteLLM_ObjectPermissionTable, UserAPIKeyAuth
from litellm.responses.mcp import litellm_proxy_mcp_handler as handler
from litellm.responses.mcp.litellm_proxy_mcp_handler import LiteLLM_Proxy_MCP_Handler as Proxy
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool as MCPTool
from pydantic import JsonValue, TypeAdapter

litellm.suppress_debug_info = True

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
LOGGER_NAME: Final = "LiteLLM"
TOOLSET_NAME_KEY: Final = "toolset_name:"
TOOLSET_PERMS_KEY: Final = "toolset_perms:"
SHORT_PREFIX_ENV: Final = "LITELLM_USE_SHORT_MCP_TOOL_PREFIX"
DATABASE_SENTINEL: Final = "case-database"

JSON: Final = TypeAdapter(JsonValue)


class Settings(TypedDict):
    separator: str
    short_prefix_enabled: bool
    disable_user_agent_tags: bool
    extra_spend_tag_headers: list[str]


class ContextInput(TypedDict):
    object_permission: dict[str, JsonValue] | None
    explicit_grants_only: bool


class SelectionInput(TypedDict):
    settings: Settings
    servers: list[dict[str, JsonValue]]
    database: bool
    toolset_found: list[str]
    toolset_errors: dict[str, str]
    permissions: dict[str, list[str]]
    permission_error: str | None
    tools: list[dict[str, JsonValue]]
    fetched_tools: list[dict[str, JsonValue]]
    allowed_servers: list[str]
    resolved_toolset_ids: list[str]
    resolved_mcp_servers: list[str]
    permission_context: ContextInput | None
    parent_request: dict[str, JsonValue] | None


class Recorder(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.messages: list[dict[str, str]] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append({"level": record.levelname.lower(), "message": record.getMessage()})


class ScriptedCache:
    def __init__(self, input_value: SelectionInput) -> None:
        self._found = input_value["toolset_found"]
        self._errors = input_value["toolset_errors"]
        self._permissions = input_value["permissions"]
        self._permission_error = input_value["permission_error"]

    async def async_get_cache(self, key: str) -> JsonValue:
        if key.startswith(TOOLSET_NAME_KEY):
            name = key.removeprefix(TOOLSET_NAME_KEY)
            message = self._errors.get(name)
            if message is not None:
                raise ValueError(message)
            if name in self._found:
                return JSON.validate_python({"toolset_id": f"id-{name}", "toolset_name": name})
            return "__not_found__"
        if not key.startswith(TOOLSET_PERMS_KEY):
            raise ValueError(f"unexpected cache key {key}")
        if self._permission_error is not None:
            raise ValueError(self._permission_error)
        return JSON.validate_python(self._permissions)


class ProxyModule(ModuleType):
    def __init__(self, cache: ScriptedCache, database: bool) -> None:
        super().__init__(PROXY_MODULE)
        self.prisma_client = DATABASE_SENTINEL if database else None
        self.user_api_key_cache = cache


class Servers:
    def __init__(self) -> None:
        self.reads = 0

    def __call__(self) -> Collection[MCPServer]:
        self.reads += 1
        return handler._registered_mcp_servers()  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L83-L88


class ToolsetLookup:
    def __init__(self, lookups: list[str], database: bool) -> None:
        self._lookups = lookups
        self._database = database

    async def __call__(self, name: str) -> bool:
        if self._database:
            self._lookups.append(name)
        return await handler._toolset_exists(name)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L100-L112


class Served:
    def __init__(self, database: bool) -> None:
        self.servers = Servers()
        self.lookups: list[str] = []
        self._database = database
        self._value: frozenset[str] | None = None

    async def compute(self, names: Collection[str]) -> frozenset[str]:
        lookup = ToolsetLookup(self.lookups, self._database)
        self._value = await handler._gateway_served_names(sorted(names), self.servers, lookup)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L115-L121
        return self._value

    async def cached(self, _names: Collection[str]) -> frozenset[str]:
        if self._value is None:
            raise ValueError("served names are computed before they are reused")
        return self._value


def apply_settings(settings: Settings) -> None:
    separator = mcp_utils.MCP_TOOL_PREFIX_SEPARATOR
    if settings["separator"] != separator:
        raise ValueError(f"LiteLLM imported the separator {separator!r} for this helper")
    os.environ[SHORT_PREFIX_ENV] = "1" if settings["short_prefix_enabled"] else "0"
    litellm.disable_add_user_agent_to_request_tags = settings["disable_user_agent_tags"]
    litellm.extra_spend_tag_headers = settings["extra_spend_tag_headers"]


def install_servers(servers: list[MCPServer]) -> None:
    global_mcp_server_manager.config_mcp_servers = {server.server_id: server for server in servers}
    global_mcp_server_manager.registry = {}


def build_auth(context: ContextInput) -> UserAPIKeyAuth:
    auth = UserAPIKeyAuth()
    permission = context["object_permission"]
    if permission is not None:
        table = LiteLLM_ObjectPermissionTable.model_validate(permission)
        auth.object_permission = table  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/verification_token.py#L57
    auth.mcp_explicit_grants_only = context["explicit_grants_only"]
    return auth


def table_view(table: LiteLLM_ObjectPermissionTable) -> JsonValue:
    servers = table.mcp_servers
    permissions = table.mcp_tool_permissions
    ordered = None if permissions is None else {server: sorted(names) for server, names in permissions.items()}
    return JSON.validate_python(
        {
            "object_permission_id": table.object_permission_id,
            "mcp_servers": None if servers is None else sorted(servers),
            "mcp_access_groups": table.mcp_access_groups,
            "mcp_tool_permissions": ordered,
            "vector_stores": table.vector_stores,
            "agents": table.agents,
            "agent_access_groups": table.agent_access_groups,
            "models": table.models,
            "mcp_toolsets": table.mcp_toolsets,
            "blocked_tools": table.blocked_tools,
            "search_tools": table.search_tools,
            "mcp_tool_search_enabled": table.mcp_tool_search_enabled,
            "skills": table.skills,
        }
    )


def context_view(permission: LiteLLM_ObjectPermissionTable | None, explicit: bool) -> JsonValue:
    if permission is None:
        return JSON.validate_python({"object_permission": None, "explicit_grants_only": explicit})
    return JSON.validate_python({"object_permission": table_view(permission), "explicit_grants_only": explicit})


async def compute(input_value: SelectionInput, recorder: Recorder) -> JsonValue:
    tools = input_value["tools"]
    served = Served(input_value["database"])
    served_names = await handler._served_mcp_path_names(tools, served.compute)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L124-L128
    split = cast(tuple[list[dict[str, JsonValue]], list[dict[str, JsonValue]]], await handler._split_mcp_tools(tools, served_names=served.cached))  # noqa: SLF001  # pyright: ignore[reportAny, reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L166-L179
    gateway, other = split
    routes = list(await Proxy.routes_through_gateway(tools, served_names=served.cached))
    context = input_value["permission_context"]
    auth = None if context is None else build_auth(context)
    updated = auth
    if gateway and input_value["resolved_toolset_ids"] and auth is not None:
        updated = await handler._apply_toolset_permissions(input_value["resolved_toolset_ids"], input_value["resolved_mcp_servers"], auth)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L191-L232
    filtered: list[MCPTool] = []
    deduplicated: list[MCPTool] = []
    tool_server_map: dict[str, str] = {}
    if gateway:
        fetched = cast(list[MCPTool], input_value["fetched_tools"])  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L389-L414
        filtered = handler._filter_mcp_tools_by_allowed_tools(mcp_tools=fetched, mcp_tools_with_litellm_proxy=gateway)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L389-L414
        deduplicated, tool_server_map = handler._deduplicate_mcp_tools(filtered, input_value["allowed_servers"])  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L355-L386
    permission = None if updated is None else context_view(updated.object_permission, updated.mcp_explicit_grants_only)
    should_use = Proxy._should_use_litellm_mcp_gateway(tools)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L153-L156
    return JSON.validate_python(
        {
            "result": {
                "served": sorted(served_names),
                "should_use_gateway": should_use,
                "routes": routes,
                "split": {"gateway_tools": gateway, "other_tools": other},
                "request_tags": request_tags(input_value["parent_request"]),
                "permission_context": permission,
                "permissions_applied": updated is not auth,
                "filtered_tools": filtered,
                "deduplicated_tools": deduplicated,
                "tool_server_map": tool_server_map,
                "diagnostics": recorder.messages,
            },
            "registry_reads": served.servers.reads,
            "toolset_lookups": served.lookups,
        }
    )


def request_tags(parent: dict[str, JsonValue] | None) -> list[str]:
    if parent is None:
        return []
    return Proxy._get_parent_request_tags(parent)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L139-L150


async def select_case(input_value: SelectionInput) -> JsonValue:
    apply_settings(input_value["settings"])
    install_servers([MCPServer.model_validate(server) for server in input_value["servers"]])
    saved_module = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = ProxyModule(ScriptedCache(input_value), input_value["database"])
    recorder = Recorder()
    logger = logging.getLogger(LOGGER_NAME)
    saved_handlers = logger.handlers
    saved_level = logger.level
    logger.handlers = [recorder]
    logger.setLevel(logging.DEBUG)
    try:
        return await compute(input_value, recorder)
    finally:
        logger.handlers = saved_handlers
        logger.setLevel(saved_level)
        if saved_module is None:
            sys.modules.pop(PROXY_MODULE, None)
        else:
            sys.modules[PROXY_MODULE] = saved_module


def run(input_value: SelectionInput) -> JsonValue:
    return asyncio.run(select_case(input_value))
