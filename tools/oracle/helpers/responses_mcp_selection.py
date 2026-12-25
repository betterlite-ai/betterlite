import asyncio
import logging
import os
import sys
from collections.abc import Collection
from types import ModuleType
from typing import Final, TypedDict, cast

import litellm
from litellm.proxy._experimental.mcp_server import utils as mcp_utils
from litellm.proxy._experimental.mcp_server.mcp_server_manager import global_mcp_server_manager
from litellm.proxy._types import LiteLLM_ObjectPermissionTable, UserAPIKeyAuth
from litellm.responses.mcp import litellm_proxy_mcp_handler as handler
from litellm.responses.mcp.litellm_proxy_mcp_handler import LiteLLM_Proxy_MCP_Handler as Proxy
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool as MCPTool
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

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


class PermissionLists(TypedDict):
    mcp_servers: list[str] | None
    mcp_tool_permissions: dict[str, list[str]] | None


class AuthView(TypedDict):
    object_permission: dict[str, JsonValue] | None


class ResultView(TypedDict):
    served: list[str]
    should_use_gateway: bool
    routes: list[bool]
    split: dict[str, JsonValue]
    request_tags: list[str]
    permission_context: JsonValue
    permissions_applied: bool
    filtered_tools: list[dict[str, JsonValue]]
    deduplicated_tools: list[dict[str, JsonValue]]
    tool_server_map: dict[str, str]
    diagnostics: list[dict[str, str]]


class AnswerView(TypedDict):
    result: ResultView
    registry_reads: int
    toolset_lookups: list[str]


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


AUTH: Final = TypeAdapter(AuthView)
LISTS: Final = TypeAdapter(PermissionLists)


class Recorder(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.messages: list[dict[str, str]] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append({"level": record.levelname.lower(), "message": record.getMessage()})


class ScriptedCache:
    def __init__(self, input_value: SelectionInput) -> None:
        self._input = input_value

    async def async_get_cache(self, key: str) -> JsonValue:
        if key.startswith(TOOLSET_NAME_KEY):
            name = key.removeprefix(TOOLSET_NAME_KEY)
            message = self._input["toolset_errors"].get(name)
            if message is not None:
                raise ValueError(message)
            if name in self._input["toolset_found"]:
                record: dict[str, JsonValue] = {"toolset_id": f"id-{name}", "toolset_name": name}
                return JSON.validate_python(record)
            return "__not_found__"
        if not key.startswith(TOOLSET_PERMS_KEY):
            raise ValueError(f"unexpected cache key {key}")
        error = self._input["permission_error"]
        if error is not None:
            raise ValueError(error)
        return JSON.validate_python(self._input["permissions"])


class ProxyModule(ModuleType):
    def __init__(self, cache: ScriptedCache, *, database: bool) -> None:
        super().__init__(PROXY_MODULE)
        self.prisma_client = DATABASE_SENTINEL if database else None
        self.user_api_key_cache = cache


class Served:
    def __init__(self, *, database: bool) -> None:
        self.reads = 0
        self.lookups: list[str] = []
        self._database = database
        self._value: frozenset[str] | None = None

    def __call__(self) -> Collection[MCPServer]:
        self.reads += 1
        return handler._registered_mcp_servers()  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L83-L88

    async def toolset_exists(self, name: str) -> bool:
        if self._database:
            self.lookups.append(name)
        return await handler._toolset_exists(name)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L100-L112

    async def compute(self, names: Collection[str]) -> frozenset[str]:
        self._value = await handler._gateway_served_names(sorted(names), self, self.toolset_exists)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L115-L121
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


def table_view(table: dict[str, JsonValue]) -> JsonValue:
    lists: PermissionLists = LISTS.validate_python(table)
    servers: list[str] | None = lists["mcp_servers"]
    sorted_servers: list[str] | None = None if servers is None else sorted(servers)
    table["mcp_servers"] = JSON.validate_python(sorted_servers)
    permissions = lists["mcp_tool_permissions"]
    ordered: dict[str, list[str]] | None = None
    if permissions is not None:
        ordered = {server: sorted(names) for server, names in permissions.items()}
    table["mcp_tool_permissions"] = JSON.validate_python(ordered)
    return table


def context_view(auth: UserAPIKeyAuth, *, explicit: bool) -> JsonValue:
    table = AUTH.validate_json(auth.model_dump_json())["object_permission"]
    context: dict[str, JsonValue] = {
        "object_permission": None if table is None else table_view(table),
        "explicit_grants_only": explicit,
    }
    return JSON.validate_python(context)


def request_tags(parent: dict[str, JsonValue] | None) -> list[str]:
    if parent is None:
        return []
    return Proxy._get_parent_request_tags(parent)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L139-L150


async def compute(input_value: SelectionInput, recorder: Recorder) -> JsonValue:
    tools = input_value["tools"]
    served = Served(database=input_value["database"])
    served_names: frozenset[str] = await handler._served_mcp_path_names(tools, served.compute)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L124-L128
    split = cast(tuple[list[dict[str, JsonValue]], list[dict[str, JsonValue]]], await Proxy._split_mcp_tools(tools, served_names=served.cached))  # noqa: E501, SLF001  # pyright: ignore[reportAny, reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L166-L179
    gateway, other = split
    routes = list(await Proxy.routes_through_gateway(tools, served_names=served.cached))
    context = input_value["permission_context"]
    auth: UserAPIKeyAuth | None = None if context is None else build_auth(context)
    updated: UserAPIKeyAuth | None = auth
    if gateway and input_value["resolved_toolset_ids"] and auth is not None:
        updated = await Proxy._apply_toolset_permissions(input_value["resolved_toolset_ids"], input_value["resolved_mcp_servers"], auth)  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L191-L232
    applied = updated is not auth
    explicit = False if context is None else context["explicit_grants_only"] or applied
    filtered: list[MCPTool] = []
    deduplicated: list[MCPTool] = []
    tool_server_map: dict[str, str] = {}
    if gateway:
        fetched = cast(list[MCPTool], input_value["fetched_tools"])  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L389-L414
        filtered = Proxy._filter_mcp_tools_by_allowed_tools(mcp_tools=fetched, mcp_tools_with_litellm_proxy=gateway)  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L389-L414
        deduplicated, tool_server_map = Proxy._deduplicate_mcp_tools(filtered, input_value["allowed_servers"])  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L355-L386
    permission = None if updated is None else context_view(updated, explicit=explicit)
    answer = AnswerView(
        result=ResultView(
            served=sorted(served_names),
            should_use_gateway=Proxy._should_use_litellm_mcp_gateway(tools),  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L153-L156
            routes=routes,
            split={
                "gateway_tools": JSON.validate_python(gateway),
                "other_tools": JSON.validate_python(other),
            },
            request_tags=request_tags(input_value["parent_request"]),
            permission_context=permission,
            permissions_applied=applied,
            filtered_tools=cast(list[dict[str, JsonValue]], filtered),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L389-L414
            deduplicated_tools=cast(list[dict[str, JsonValue]], deduplicated),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L355-L386
            tool_server_map=tool_server_map,
            diagnostics=recorder.messages,
        ),
        registry_reads=served.reads,
        toolset_lookups=served.lookups,
    )
    return JSON.validate_python(answer)


def run(input_value: SelectionInput) -> JsonValue:
    apply_settings(input_value["settings"])
    install_servers([MCPServer.model_validate(server) for server in input_value["servers"]])  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/mcp_server/mcp_server_manager.py#L88
    saved_module = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = ProxyModule(
        ScriptedCache(input_value), database=input_value["database"]
    )
    recorder = Recorder()
    logger = logging.getLogger(LOGGER_NAME)
    saved_handlers = logger.handlers
    saved_level = logger.level
    logger.handlers = [recorder]
    logger.setLevel(logging.DEBUG)
    try:
        return asyncio.run(compute(input_value, recorder))
    finally:
        logger.handlers = saved_handlers
        logger.setLevel(saved_level)
        if saved_module is None:
            sys.modules.pop(PROXY_MODULE, None)
        else:
            sys.modules[PROXY_MODULE] = saved_module
