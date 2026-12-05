import asyncio
import logging
from collections.abc import Awaitable, Callable
from typing import Final, Literal, TypedDict, cast

import litellm
from litellm.responses import main as responses_main
from litellm.responses.mcp.mcp_streaming_iterator import MCPEnhancedStreamingIterator
from litellm.types.llms.openai import ResponsesAPIResponse, ToolChoice, ToolParam
from litellm.types.vector_stores import VectorStoreSearchResponse, VectorStoreSearchResult
from litellm.vector_stores import main as vector_stores_main
from pydantic import JsonValue, TypeAdapter

litellm.suppress_debug_info = True

FORWARDED: Final = ("input", "model", "tools", "previous_response_id")
LITELLM_LOGGER: Final = "LiteLLM"
Dispatch = Callable[..., Awaitable[ResponsesAPIResponse | MCPEnhancedStreamingIterator] | None]

JSON: Final = TypeAdapter(JsonValue)
CALL: Final = TypeAdapter(dict[str, JsonValue])


class OutputItem(TypedDict):
    type: str


class Answer(TypedDict):
    id: str
    output: list[OutputItem]


ANSWER: Final = TypeAdapter(Answer)


class RequestSpec(TypedDict):
    input: str
    model: str
    previous_response_id: str | None


class CallSpec(TypedDict):
    store: bool | None
    stream: bool | None
    tool_choice: ToolChoice | None


class ScriptSpec(TypedDict):
    responses: list[dict[str, JsonValue]]
    tool_results: list[dict[str, JsonValue]]
    search_results: list[VectorStoreSearchResult]


class CaseInput(TypedDict):
    scenario: Literal["native", "gateway", "file_search", "direct", "streaming"]
    request: RequestSpec
    call: CallSpec
    tools: list[ToolParam] | None
    kwargs: dict[str, object]  # ast-grep-ignore: no-loose-types
    file_search: bool
    skip_mcp_handler: bool
    script: ScriptSpec


class _Scripted(ResponsesAPIResponse):
    def __str__(self) -> str:
        return self.id


class _ProviderCalls:
    def __init__(self, responses: list[dict[str, JsonValue]]) -> None:
        self._responses = [_Scripted.model_validate(item) for item in responses]
        self.calls: list[dict[str, JsonValue]] = []

    async def __call__(
        self, *_args: object, **kwargs: object  # ast-grep-ignore: no-loose-types
    ) -> ResponsesAPIResponse:
        self.calls.append(CALL.validate_python(kwargs))
        return self._responses.pop(0)


class _Searches:
    def __init__(self, results: list[VectorStoreSearchResult]) -> None:
        self.results = results
        self.calls: list[dict[str, JsonValue]] = []

    async def __call__(
        self, *_args: object, **kwargs: object  # ast-grep-ignore: no-loose-types
    ) -> VectorStoreSearchResponse:
        self.calls.append(CALL.validate_python(kwargs))
        return VectorStoreSearchResponse(data=self.results)


class _Diagnostics(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.entries: list[dict[str, JsonValue]] = []

    def emit(self, record: logging.LogRecord) -> None:
        message = record.getMessage()
        if message.startswith("Initial response") or (
            message.startswith("Created ") and message.endswith("MCP discovery events")
        ):
            self.entries.append({"level": record.levelname.lower(), "message": message})


try_mcp_gateway, try_file_search = cast(Dispatch, responses_main._responses_try_dispatch_mcp_gateway), cast(Dispatch, responses_main._responses_try_dispatch_emulated_file_search)  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L967-L1124


def _named(call: CallSpec) -> dict[str, object]:  # ast-grep-ignore: no-loose-types
    return {
        "include": None,
        "instructions": None,
        "max_output_tokens": None,
        "prompt": None,
        "metadata": None,
        "parallel_tool_calls": None,
        "reasoning": None,
        "store": call["store"],
        "background": None,
        "stream": call["stream"],
        "temperature": None,
        "text": None,
        "tool_choice": call["tool_choice"],
        "top_p": None,
        "truncation": None,
        "user": None,
        "extra_headers": None,
        "extra_query": None,
        "extra_body": None,
        "timeout": None,
        "custom_llm_provider": None,
    }


def _mcp_args(value: CaseInput) -> dict[str, object]:  # ast-grep-ignore: no-loose-types
    request = value["request"]
    return {
        "tools": value["tools"],
        "input": request["input"],
        "model": request["model"],
        "previous_response_id": request["previous_response_id"],
        **_named(value["call"]),
        "kwargs": value["kwargs"],
        "_is_async": True,
        "skip_mcp_handler": value["skip_mcp_handler"],
    }


def _file_search_args(value: CaseInput) -> dict[str, object]:  # ast-grep-ignore: no-loose-types
    request = value["request"]
    return {
        "tools": value["tools"],
        "input": request["input"],
        "model": request["model"],
        "previous_response_id": request["previous_response_id"],
        "responses_api_provider_config": None,
        "use_chat_completions_api": False,
        "service_tier": None,
        "safety_identifier": None,
        "text_format": None,
        "allowed_openai_params": None,
        **_named(value["call"]),
        "kwargs": value["kwargs"],
        "_is_async": True,
    }


def _call_view(recorded: dict[str, JsonValue]) -> dict[str, JsonValue]:
    forwarded = {name: recorded.get(name) for name in FORWARDED}
    params = {name: item for name, item in recorded.items() if name not in FORWARDED}
    return {
        "input": forwarded["input"],
        "model": forwarded["model"],
        "tools": forwarded["tools"],
        "previous_response_id": forwarded["previous_response_id"],
        "params": params,
    }


def _search_view(recorded: dict[str, JsonValue], count: int) -> dict[str, JsonValue]:
    return {
        "vector_store_id": recorded.get("vector_store_id"),
        "query": recorded.get("query"),
        "result_count": count,
        "failed": False,
    }


def _answer_view(response: ResponsesAPIResponse) -> dict[str, JsonValue]:
    answer = ANSWER.validate_json(response.model_dump_json())
    return {"id": answer["id"], "output_types": [item["type"] for item in answer["output"]]}


def _view(
    path: str,
    calls: list[dict[str, JsonValue]],
    diagnostics: list[dict[str, JsonValue]],
    searches: list[dict[str, JsonValue]],
    outcome: dict[str, JsonValue],
) -> dict[str, JsonValue]:
    return {
        "path": path,
        "calls": calls,
        "diagnostics": diagnostics,
        "searches": searches,
        "answer": outcome.get("answer"),
        "streaming": outcome.get("streaming"),
    }


async def _dispatch(value: CaseInput) -> dict[str, JsonValue]:
    provider = _ProviderCalls(value["script"]["responses"])
    searches = _Searches(value["script"]["search_results"])
    responses_main.aresponses = provider
    vector_stores_main.asearch = searches
    capture = _Diagnostics()
    logger = logging.getLogger(LITELLM_LOGGER)
    previous_level = logger.level
    logger.setLevel(logging.DEBUG)
    logger.addHandler(capture)
    try:
        handled = try_mcp_gateway(**_mcp_args(value))
        path = "handled"
        if handled is None:
            handled = try_file_search(**_file_search_args(value))
            path = "file_search"
        if handled is None:
            return _view("direct", [], capture.entries, [], {})
        outcome = await handled
    finally:
        logger.removeHandler(capture)
        logger.setLevel(previous_level)
    calls = [_call_view(item) for item in provider.calls]
    found = (
        [_search_view(item, len(searches.results)) for item in searches.calls]
        if path == "file_search"
        else []
    )
    match outcome:
        case MCPEnhancedStreamingIterator():
            streaming = {"discovery_events": len(outcome.mcp_events)}
            return _view("streaming", calls, capture.entries, [], {"streaming": streaming})
        case ResponsesAPIResponse():
            return _view(path, calls, capture.entries, found, {"answer": _answer_view(outcome)})
    raise ValueError("the dispatch answer has no known type")


def run(input_value: CaseInput) -> JsonValue:
    return JSON.validate_python(asyncio.run(_dispatch(input_value)))
