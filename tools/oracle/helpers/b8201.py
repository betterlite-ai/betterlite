import asyncio
import io
import json
from collections.abc import Iterable, Mapping
from contextlib import redirect_stdout
from typing import Final, Literal, Protocol, TypedDict

from litellm.caching.dual_cache import DualCache
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    global_mcp_server_manager,
)
from litellm.proxy._experimental.mcp_server.semantic_tool_filter import (
    SemanticMCPToolFilter,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.hooks.mcp_semantic_filter.hook import (
    SemanticToolFilterConfig,
    SemanticToolFilterHook,
)
from litellm.types.utils import CallTypesLiteral
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from b4685 import Configured, Tool, ToolFilterCalls, make_filter, make_router

SEED_QUERY: Final = "seed"


class PreCallInput(TypedDict):
    operation: Literal["pre_call"]
    enabled: bool
    embedding_model: str
    top_k: int
    similarity_threshold: float
    vectors: dict[str, list[float]]
    seed_tools: list[Tool]
    expanded: list[dict[str, object]]  # ast-grep-ignore: no-loose-types
    request: dict[str, JsonValue]
    call_type: CallTypesLiteral


class InitializeInput(TypedDict):
    operation: Literal["initialize"]
    config: dict[str, JsonValue] | None
    use_router: bool


class SettingsReport(TypedDict):
    embedding_model: str
    top_k: int
    similarity_threshold: float


class InitializeReport(TypedDict):
    initialized: bool
    settings: SettingsReport | None
    has_tool_router: bool


class PreCallReport(TypedDict):
    data: dict[str, JsonValue]
    headers: dict[str, str] | None


class Hook(Protocol):
    async def async_pre_call_hook(
        self,
        user_api_key_dict: UserAPIKeyAuth,
        cache: DualCache,
        data: dict[str, JsonValue],
        call_type: CallTypesLiteral,
    ) -> object: ...  # ast-grep-ignore: no-loose-types

    async def async_post_call_response_headers_hook(  # ast-grep-ignore: no-long-names
        self,
        data: dict[str, JsonValue],
        user_api_key_dict: UserAPIKeyAuth,
        response: JsonValue,
    ) -> dict[str, str] | None: ...


class ScriptedHook(SemanticToolFilterHook):
    expanded: list[dict[str, object]]  # ast-grep-ignore: no-loose-types

    @override
    async def _expand_mcp_tools(
        self,
        tools: Iterable[Mapping[str, object]],  # ast-grep-ignore: no-loose-types
        user_api_key_dict: UserAPIKeyAuth,
    ) -> list[dict[str, object]]:  # ast-grep-ignore: no-loose-types
        _ = tools, user_api_key_dict
        return self.expanded


PRE_CALL: Final[TypeAdapter[PreCallInput]] = TypeAdapter(PreCallInput)
INITIALIZE: Final[TypeAdapter[InitializeInput]] = TypeAdapter(InitializeInput)
CONFIG: Final[TypeAdapter[SemanticToolFilterConfig]] = TypeAdapter(
    SemanticToolFilterConfig
)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


def initialize_report(hook: SemanticToolFilterHook | None) -> InitializeReport:
    if hook is None:
        return {"initialized": False, "settings": None, "has_tool_router": False}
    instance = hook.filter
    return {
        "initialized": True,
        "settings": {
            "embedding_model": instance.embedding_model,
            "top_k": instance.top_k,
            "similarity_threshold": instance.similarity_threshold,
        },
        "has_tool_router": instance.tool_router is not None,
    }


def run_initialize(value: InitializeInput) -> JsonValue:
    manager = global_mcp_server_manager
    manager.registry = {}
    manager.config_mcp_servers = {}
    router = make_router({}) if value["use_router"] else None
    raw_config = value["config"]
    config = None if raw_config is None else CONFIG.validate_python(raw_config)
    hook = asyncio.run(SemanticToolFilterHook.initialize_from_config(config, router))
    return JSON.validate_json(json.dumps(initialize_report(hook)))


async def seed_index(value: PreCallInput, instance: SemanticMCPToolFilter) -> None:
    if not value["enabled"] or not value["seed_tools"]:
        return
    calls: ToolFilterCalls = instance
    _ = await calls.filter_tools(SEED_QUERY, value["seed_tools"])


async def run_hooks(
    hook: Hook, data: dict[str, JsonValue], call_type: CallTypesLiteral
) -> dict[str, str] | None:
    cache = DualCache()
    _ = await hook.async_pre_call_hook(UserAPIKeyAuth(), cache, data, call_type)
    return await hook.async_post_call_response_headers_hook(
        data, UserAPIKeyAuth(), None
    )


async def pre_call_outcome(value: PreCallInput) -> PreCallReport:
    configured = Configured(
        embedding_model=value["embedding_model"],
        enabled=value["enabled"],
        top_k=value["top_k"],
        similarity_threshold=value["similarity_threshold"],
        vectors=value["vectors"],
    )
    instance = make_filter(configured)
    await seed_index(value, instance)
    hook = ScriptedHook(instance)
    hook.expanded = value["expanded"]
    data = value["request"]
    headers = await run_hooks(hook, data, value["call_type"])
    return {"data": data, "headers": headers}


def run_pre_call(value: PreCallInput) -> JsonValue:
    outcome = asyncio.run(pre_call_outcome(value))
    return JSON.validate_json(json.dumps(outcome))


def run(value: dict[str, JsonValue]) -> JsonValue:
    with redirect_stdout(io.StringIO()):
        operation = value["operation"]
        if operation == "pre_call":
            return run_pre_call(PRE_CALL.validate_python(value))
        if operation == "initialize":
            return run_initialize(INITIALIZE.validate_python(value))
        raise ValueError(f"unknown semantic filter hook operation: {operation}")
