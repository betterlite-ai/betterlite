import asyncio
import io
import json
from contextlib import redirect_stdout
from typing import Final, Literal, Protocol, TypedDict

from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    global_mcp_server_manager,
)
from litellm.proxy._experimental.mcp_server.semantic_tool_filter import (
    SemanticMCPToolFilter,
)
from litellm.router import Router
from litellm.types.utils import Embedding, EmbeddingResponse
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override


class Configured(TypedDict):
    embedding_model: str
    enabled: bool
    top_k: int
    similarity_threshold: float
    vectors: dict[str, list[float]]


class InitInput(Configured):
    operation: Literal["init"]


class BuildInput(Configured):
    operation: Literal["build"]


class Tool(TypedDict):
    name: str
    description: str


class FilterInput(Configured):
    operation: Literal["filter"]
    query: str
    tools: list[Tool]
    requested_top_k: int | None


class Message(TypedDict):
    role: str
    content: str | list[JsonValue] | None


class ExtractInput(TypedDict):
    operation: Literal["extract_query"]
    messages: list[Message]


class StateReport(TypedDict):
    enabled: bool
    embedding_model: str
    top_k: int
    similarity_threshold: float
    has_tool_router: bool
    context_window_error: str | None


class FilterReport(TypedDict):
    tool_names: list[str]
    has_tool_router: bool
    context_window_error: str | None


INIT: Final[TypeAdapter[InitInput]] = TypeAdapter(InitInput)
BUILD: Final[TypeAdapter[BuildInput]] = TypeAdapter(BuildInput)
FILTER: Final[TypeAdapter[FilterInput]] = TypeAdapter(FilterInput)
EXTRACT: Final[TypeAdapter[ExtractInput]] = TypeAdapter(ExtractInput)
TOOLS: Final[TypeAdapter[list[Tool]]] = TypeAdapter(list[Tool])
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class ToolFilterCalls(Protocol):
    async def filter_tools(
        self,
        query: str,
        available_tools: list[Tool],
        top_k: int | None = None,
    ) -> list[Tool]: ...


class _ReplayRouter(Router):
    vectors: dict[str, list[float]]

    @override
    def embedding(
        self,
        model: str,
        input: str | list[str],  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5863
        is_async: bool | None = False,
        **_kwargs: JsonValue,
    ) -> EmbeddingResponse:
        return replay_response(self.vectors, model, input)

    @override
    async def aembedding(
        self,
        model: str,
        input: str | list[str],  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5930
        is_async: bool | None = True,
        **_kwargs: JsonValue,
    ) -> EmbeddingResponse:
        return replay_response(self.vectors, model, input)


def replay_response(
    vectors: dict[str, list[float]],
    model: str,
    input_value: str | list[str],
) -> EmbeddingResponse:
    texts: list[str] = []
    match input_value:
        case str():
            texts = [input_value]
        case list():
            texts = input_value
    data = [
        Embedding(embedding=vectors[text], index=index, object="embedding")
        for index, text in enumerate(texts)
    ]
    return EmbeddingResponse(model=model, data=data)


def make_router(vectors: dict[str, list[float]]) -> _ReplayRouter:
    router = _ReplayRouter()
    router.vectors = vectors
    return router


def make_filter(value: Configured) -> SemanticMCPToolFilter:
    instance = SemanticMCPToolFilter(
        embedding_model=value["embedding_model"],
        litellm_router_instance=make_router(value["vectors"]),
        top_k=value["top_k"],
        similarity_threshold=value["similarity_threshold"],
        enabled=value["enabled"],
    )
    return instance


def state_report(instance: SemanticMCPToolFilter) -> StateReport:
    return {
        "enabled": instance.enabled,
        "embedding_model": instance.embedding_model,
        "top_k": instance.top_k,
        "similarity_threshold": instance.similarity_threshold,
        "has_tool_router": instance.tool_router is not None,
        "context_window_error": instance.context_window_error,
    }


def filter_report(instance: SemanticMCPToolFilter, tool_names: list[str]) -> FilterReport:
    return {
        "tool_names": tool_names,
        "has_tool_router": instance.tool_router is not None,
        "context_window_error": instance.context_window_error,
    }


def run_init(value: InitInput) -> JsonValue:
    report = state_report(make_filter(value))
    return JSON.validate_json(json.dumps(report))


def run_build(value: BuildInput) -> JsonValue:
    instance = make_filter(value)
    manager = global_mcp_server_manager
    manager.registry = {}
    manager.config_mcp_servers = {}
    asyncio.run(instance.build_router_from_mcp_registry())
    return JSON.validate_json(json.dumps(state_report(instance)))


def run_filter(value: FilterInput) -> JsonValue:
    instance = make_filter(value)
    calls: ToolFilterCalls = instance
    filtered = asyncio.run(
        calls.filter_tools(value["query"], value["tools"], value["requested_top_k"])
    )
    picked = TOOLS.validate_python(filtered)
    report = filter_report(instance, [tool["name"] for tool in picked])
    return JSON.validate_json(json.dumps(report))


def run_extract(value: ExtractInput) -> JsonValue:
    instance = SemanticMCPToolFilter(
        embedding_model="unused-embedding",
        litellm_router_instance=make_router({}),
        top_k=10,
        similarity_threshold=0.3,
        enabled=True,
    )
    return instance.extract_user_query(value["messages"])


def run(value: dict[str, JsonValue]) -> JsonValue:
    with redirect_stdout(io.StringIO()):
        operation = value["operation"]
        if operation == "init":
            return run_init(INIT.validate_python(value))
        if operation == "build":
            return run_build(BUILD.validate_python(value))
        if operation == "filter":
            return run_filter(FILTER.validate_python(value))
        if operation == "extract_query":
            return run_extract(EXTRACT.validate_python(value))
        raise ValueError(f"unknown semantic filter operation: {operation}")
