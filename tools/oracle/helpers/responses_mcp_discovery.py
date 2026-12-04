import asyncio
import logging
import os
import sys
from collections.abc import Mapping, Sequence
from types import ModuleType
from typing import Final, TypeAlias, TypedDict, cast

import litellm
from litellm.proxy._experimental.mcp_server import server as gateway_server
from litellm.proxy._experimental.mcp_server.faults.list_outcomes import AggregateToolListing
from litellm.proxy._experimental.mcp_server.mcp_server_manager import global_mcp_server_manager
from litellm.proxy._types import UserAPIKeyAuth
from litellm.responses.mcp.litellm_proxy_mcp_handler import LiteLLM_Proxy_MCP_Handler as Proxy
from litellm.responses.mcp.request_context import MCPRequestContext
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Tool as MCPTool
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

litellm.suppress_debug_info = True

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
LOGGER_NAME: Final = "LiteLLM"
TOOLSET_NAME_KEY: Final = "toolset_name:"
HEADER_ENV: Final = "LITELLM_MCP_CLIENT_SIDE_AUTH_HEADER_NAME"
DATABASE_SENTINEL: Final = "case-database"
TOOLSET_DENIED: Final = "Key does not have access to toolset "
TOOLSET_FAILED: Final = "Could not resolve "


class RequestInput(TypedDict, total=False):
    secret_fields: dict[str, JsonValue]
    user_api_key_auth: dict[str, JsonValue]
    metadata: dict[str, JsonValue]
    litellm_metadata: dict[str, JsonValue]
    litellm_params: dict[str, JsonValue]
    proxy_server_request: dict[str, JsonValue]
    litellm_trace_id: str
    litellm_call_id: str
    model: str
    guardrails: list[JsonValue]
    guardrail_config: dict[str, JsonValue]


class DiscoveryInput(TypedDict):
    settings: dict[str, JsonValue]
    request: RequestInput
    servers: list[dict[str, JsonValue]]
    database: bool
    toolset_errors: dict[str, str]
    tools: list[dict[str, JsonValue]]
    gateway_tools: list[dict[str, JsonValue]]
    fetched_tools: list[dict[str, JsonValue]]
    allowed_server_ids: list[str]


class ListingCall(TypedDict):
    auth: str | None
    servers: list[str] | None
    mcp_auth_header: str | None
    mcp_server_auth_headers: dict[str, dict[str, str]] | None
    raw_headers: dict[str, str] | None
    litellm_trace_id: str | None
    request_tags: list[str]
    log_list_tools_to_spendlogs: bool
    list_tools_log_source: str | None


JSON: Final = TypeAdapter(JsonValue)
IDENTITY: Final = TypeAdapter(dict[str, JsonValue])
TEXT: Final = TypeAdapter(str)
OPTIONAL_TEXT: Final = TypeAdapter(str | None)
SCHEMA: Final = TypeAdapter(dict[str, JsonValue])

AuthValue: TypeAlias = JsonValue | UserAPIKeyAuth
Args: TypeAlias = dict[str, AuthValue | dict[str, AuthValue]]


class Recorder(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.messages: list[dict[str, str]] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append({"level": record.levelname.lower(), "message": record.getMessage()})


class ScriptedCache:
    def __init__(self, errors: dict[str, str]) -> None:
        self._errors = errors

    async def async_get_cache(self, key: str) -> JsonValue:
        if not key.startswith(TOOLSET_NAME_KEY):
            raise ValueError(f"unexpected cache key {key}")
        message = self._errors.get(key.removeprefix(TOOLSET_NAME_KEY))
        if message is not None:
            raise ValueError(message)
        return "__not_found__"


class ProxyModule(ModuleType):
    def __init__(self, cache: ScriptedCache, *, database: bool) -> None:
        super().__init__(PROXY_MODULE)
        self.prisma_client = DATABASE_SENTINEL if database else None
        self.user_api_key_cache = cache
        self.general_settings: dict[str, JsonValue] = {}


class Listing:
    def __init__(self, tools: list[MCPTool]) -> None:
        self._tools = tools
        self.calls: list[ListingCall] = []

    async def __call__(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/operations.py#L944-L955
        self,
        user_api_key_auth: UserAPIKeyAuth | None,
        mcp_auth_header: str | None,
        mcp_servers: list[str] | None,
        mcp_server_auth_headers: dict[str, dict[str, str]] | None = None,
        log_list_tools_to_spendlogs: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/operations.py#L944-L955
        list_tools_log_source: str | None = None,
        litellm_trace_id: str | None = None,
        request_tags: list[str] | None = None,
        raw_headers: dict[str, str] | None = None,
    ) -> AggregateToolListing:
        self.calls.append(
            {
                "auth": None if user_api_key_auth is None else user_api_key_auth.user_id,
                "servers": mcp_servers,
                "mcp_auth_header": mcp_auth_header,
                "mcp_server_auth_headers": mcp_server_auth_headers,
                "raw_headers": raw_headers,
                "litellm_trace_id": litellm_trace_id,
                "request_tags": [] if request_tags is None else request_tags,
                "log_list_tools_to_spendlogs": log_list_tools_to_spendlogs,
                "list_tools_log_source": list_tools_log_source,
            }
        )
        return AggregateToolListing(tools=self._tools, outcomes={})


class AllowedIds:
    def __init__(self, ids: list[str]) -> None:
        self._ids = ids

    async def __call__(self, _user_api_key_auth: UserAPIKeyAuth | None = None) -> list[str]:
        return self._ids


def identity_in(bucket: dict[str, JsonValue] | None) -> str | None:
    if bucket is None:
        return None
    value = bucket.get("user_api_key_auth")
    if value is None:
        return None
    return TEXT.validate_python(IDENTITY.validate_python(value)["user_id"])


def install_auth(kwargs: Args, request: RequestInput) -> None:
    top = request.get("user_api_key_auth")
    if top is not None:
        user_id = TEXT.validate_python(IDENTITY.validate_python(top)["user_id"])
        kwargs["user_api_key_auth"] = UserAPIKeyAuth(user_id=user_id)
    litellm_metadata = request.get("litellm_metadata")
    metadata = request.get("metadata")
    for key, bucket in (("litellm_metadata", litellm_metadata), ("metadata", metadata)):
        bucket_user = identity_in(bucket)
        if bucket is not None and bucket_user is not None:
            installed: dict[str, AuthValue] = dict(bucket)
            installed["user_api_key_auth"] = UserAPIKeyAuth(user_id=bucket_user)
            kwargs[key] = installed


def tools_of(values: list[dict[str, JsonValue]]) -> list[MCPTool]:
    tools: list[MCPTool] = []
    for value in values:
        description = OPTIONAL_TEXT.validate_python(value.get("description"))
        schema = SCHEMA.validate_python(value["inputSchema"])
        name = TEXT.validate_python(value["name"])
        tools.append(MCPTool(name=name, description=description, input_schema=schema))
    return tools


def patch_gateway(listing: Listing, allowed: AllowedIds) -> None:
    object.__setattr__(gateway_server, "_get_tools_from_mcp_servers", listing)
    object.__setattr__(global_mcp_server_manager, "get_allowed_mcp_servers", allowed)


def nested(value: Mapping[str, Mapping[str, str]] | None) -> dict[str, dict[str, str]] | None:
    if value is None:
        return None
    return {name: dict(entries) for name, entries in value.items()}


# ast-grep-ignore: no-loose-types - a guardrail mapping holds values JSON cannot type
def plain_mapping(mapping: Mapping[str, object]) -> dict[str, JsonValue]:
    plain_map: dict[str, JsonValue] = {key: plain(item) for key, item in mapping.items()}
    return plain_map


def plain(value: object) -> JsonValue:  # ast-grep-ignore: no-loose-types  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/request_context.py#L93-L142
    if isinstance(value, Mapping):  # ast-grep-ignore: no-isinstance
        return JSON.validate_python(plain_mapping(cast(Mapping[str, object], value)))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/request_context.py#L108-L136
    if isinstance(value, (list, tuple)):  # ast-grep-ignore: no-isinstance
        plain_list: list[JsonValue] = [plain(item) for item in cast(Sequence[object], value)]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/request_context.py#L119-L132
        return JSON.validate_python(plain_list)
    return JSON.validate_python(value)


def diagnostics(recorder: Recorder) -> list[JsonValue]:
    found: list[JsonValue] = []
    for message in recorder.messages:
        text = message["message"]
        unresolved = text.startswith(TOOLSET_FAILED) and " as toolset: " in text
        if text.startswith(TOOLSET_DENIED) or unresolved:
            found.append(JSON.validate_python(message))
    return found


def answer(
    context: MCPRequestContext, listing: Listing, recorder: Recorder, tools: list[MCPTool],
    mapping: dict[str, str],
) -> JsonValue:
    guardrail = context.guardrail_context
    view = {
        "context": {
            "user_id": (
                None if context.user_api_key_auth is None else context.user_api_key_auth.user_id
            ),
            "mcp_auth_header": context.mcp_auth_header,
            "mcp_server_auth_headers": nested(context.mcp_server_auth_headers),
            "oauth2_headers": (
                None if context.oauth2_headers is None else dict(context.oauth2_headers)
            ),
            "raw_headers": None if context.raw_headers is None else dict(context.raw_headers),
            "request_tags": [] if context.request_tags is None else list(context.request_tags),
            "litellm_trace_id": context.litellm_trace_id,
            "litellm_call_id": context.litellm_call_id,
            "guardrail_context": None if guardrail is None else plain(guardrail),
        },
        "mcp_tools": [
            {
                "name": tool.name,
                "description": tool.description,
                "inputSchema": SCHEMA.validate_json(tool.model_dump_json())["input_schema"],
            }
            for tool in tools
        ],
        "tool_server_map": JSON.validate_python(mapping),
        "diagnostics": diagnostics(recorder),
        "listing_calls": JSON.validate_python(listing.calls),
    }
    return JSON.validate_python(view)


async def compute(input_value: DiscoveryInput, recorder: Recorder) -> JsonValue:
    request = input_value["request"]
    kwargs: Args = cast(Args, dict(request))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/request_context.py#L62-L67
    install_auth(kwargs, request)
    context = MCPRequestContext.resolve(kwargs, input_value["tools"])
    listing = Listing(tools_of(input_value["fetched_tools"]))
    patch_gateway(listing, AllowedIds(input_value["allowed_server_ids"]))
    found, mapping = await Proxy._process_mcp_tools_without_openai_transform(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L450-L503
        user_api_key_auth=context.user_api_key_auth,
        mcp_tools_with_litellm_proxy=input_value["gateway_tools"],
        litellm_trace_id=context.litellm_trace_id,
        mcp_auth_header=context.mcp_auth_header,
        mcp_server_auth_headers=nested(context.mcp_server_auth_headers),
        request_tags=[] if context.request_tags is None else list(context.request_tags),
        raw_headers=None if context.raw_headers is None else dict(context.raw_headers),
    )
    return answer(context, listing, recorder, found, mapping)


def run(input_value: DiscoveryInput) -> JsonValue:
    os.environ[HEADER_ENV] = TEXT.validate_python(input_value["settings"]["header_name"])
    servers = [MCPServer.model_validate(value) for value in input_value["servers"]]  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/mcp_server/mcp_server_manager.py#L88
    global_mcp_server_manager.config_mcp_servers = {server.server_id: server for server in servers}
    global_mcp_server_manager.registry = {}
    cache = ScriptedCache(input_value["toolset_errors"])
    saved_module = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = ProxyModule(cache, database=input_value["database"])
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
