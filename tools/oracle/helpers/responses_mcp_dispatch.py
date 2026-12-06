import asyncio
import logging
from collections.abc import Awaitable, Sequence
from typing import Final, Literal, Protocol, TypedDict, cast

import litellm
from litellm.responses import main as responses_main
from litellm.responses.mcp.mcp_streaming_iterator import MCPEnhancedStreamingIterator
from litellm.types.llms.openai import ResponsesAPIResponse
from litellm.vector_stores import main as vector_stores_main
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

litellm.suppress_debug_info = True

FORWARDED: Final = ("input", "model", "tools", "previous_response_id")
LITELLM_LOGGER: Final = "LiteLLM"
INITIAL: Final = "Initial response"
DISCOVERY: Final = "MCP discovery events"

JSON: Final = TypeAdapter(JsonValue)
CALL: Final = TypeAdapter(dict[str, JsonValue])
RESPONSE: Final = TypeAdapter(ResponsesAPIResponse)


class Identifier(TypedDict):
    id: str


class OutputItem(TypedDict):
    type: str


class Answer(TypedDict):
    id: str
    output: list[OutputItem]


class Diagnostic(TypedDict):
    level: str
    message: str


class RequestSpec(TypedDict):
    input: JsonValue
    model: str
    previous_response_id: str | None


class CallSpec(TypedDict):
    store: bool | None
    stream: bool | None
    tool_choice: JsonValue


class ScriptSpec(TypedDict):
    responses: list[JsonValue]
    tool_results: list[JsonValue]
    search_results: list[JsonValue]


class CaseInput(TypedDict):
    scenario: Literal["native", "gateway", "file_search", "direct", "streaming"]
    request: RequestSpec
    call: CallSpec
    tools: list[JsonValue] | None
    kwargs: dict[str, JsonValue]
    file_search: bool
    skip_mcp_handler: bool
    script: ScriptSpec


class Dispatch(Protocol):
    def __call__(
        self, **kwargs: JsonValue
    ) -> Awaitable[ResponsesAPIResponse | MCPEnhancedStreamingIterator] | None: ...


IDENTIFIER: Final = TypeAdapter(Identifier)
ANSWER: Final = TypeAdapter(Answer)

try_mcp_gateway, try_file_search = cast(Dispatch, responses_main._responses_try_dispatch_mcp_gateway), cast(Dispatch, responses_main._responses_try_dispatch_emulated_file_search)  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L967-L1124


class _ProviderCalls:
    def __init__(self, responses: list[JsonValue]) -> None:
        self.ids: list[str] = [
            IDENTIFIER.validate_python(item)["id"] for item in responses
        ]
        self._responses: list[ResponsesAPIResponse] = [
            RESPONSE.validate_python(item) for item in responses
        ]
        self.calls: list[dict[str, JsonValue]] = []

    async def __call__(self, **kwargs: JsonValue) -> ResponsesAPIResponse:
        self.calls.append(CALL.validate_python(kwargs))
        return self._responses.pop(0)


class _Searches:
    def __init__(self, results: list[JsonValue]) -> None:
        self.results = results
        self.requests: list[dict[str, JsonValue]] = []

    async def __call__(self, *, vector_store_id: str, query: str) -> JsonValue:
        self.requests.append({"vector_store_id": vector_store_id, "query": query})
        return {"data": self.results}


class _Diagnostics(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.entries: list[Diagnostic] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        message = record.getMessage()
        if message.startswith(INITIAL) or (
            message.startswith("Created ") and message.endswith(DISCOVERY)
        ):
            self.entries.append({"level": record.levelname.lower(), "message": message})


def _named(call: CallSpec) -> dict[str, JsonValue]:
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


def _dispatch_args(value: CaseInput) -> dict[str, JsonValue]:
    request = value["request"]
    return {
        "tools": value["tools"],
        "input": request["input"],
        "model": request["model"],
        "previous_response_id": request["previous_response_id"],
        **_named(value["call"]),
        "kwargs": value["kwargs"],
        "_is_async": True,
    }


def _mcp_args(value: CaseInput) -> dict[str, JsonValue]:
    args = _dispatch_args(value)
    args["skip_mcp_handler"] = value["skip_mcp_handler"]
    return args


def _file_search_args(value: CaseInput) -> dict[str, JsonValue]:
    args = _dispatch_args(value)
    args["responses_api_provider_config"] = None
    args["use_chat_completions_api"] = False
    args["service_tier"] = None
    args["safety_identifier"] = None
    args["text_format"] = None
    args["allowed_openai_params"] = None
    return args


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
    kinds: list[JsonValue] = [item["type"] for item in answer["output"]]
    return {"id": answer["id"], "output_types": kinds}


def _diagnostic(entry: Diagnostic, initial_id: str) -> dict[str, JsonValue]:
    message = entry["message"]
    if message.startswith(INITIAL):
        message = f"{INITIAL} {initial_id}"
    return {"level": entry["level"], "message": message}


def _view(
    path: str,
    calls: Sequence[JsonValue],
    diagnostics: Sequence[JsonValue],
    searches: Sequence[JsonValue],
    outcome: dict[str, JsonValue],
) -> dict[str, JsonValue]:
    return {
        "path": path,
        "calls": list(calls),
        "diagnostics": list(diagnostics),
        "searches": list(searches),
        "answer": outcome.get("answer"),
        "streaming": outcome.get("streaming"),
    }


async def _dispatch(value: CaseInput) -> dict[str, JsonValue]:
    provider = _ProviderCalls(value["script"]["responses"])
    searcher = _Searches(value["script"]["search_results"])
    object.__setattr__(responses_main, "aresponses", provider)
    object.__setattr__(vector_stores_main, "asearch", searcher)
    capture = _Diagnostics()
    logger = logging.getLogger(LITELLM_LOGGER)
    previous_handlers = logger.handlers
    previous_level = logger.level
    # LiteLLM routes records below WARNING to stdout, so its own handler would mix the debug
    # lines into dispatch.py's JSON answer; only the recorder stays attached while the call runs
    logger.handlers = [capture]
    logger.setLevel(logging.DEBUG)
    try:
        handled = try_mcp_gateway(**_mcp_args(value))
        path = "handled"
        if handled is None:
            handled = try_file_search(**_file_search_args(value))
            path = "file_search"
        if handled is None:
            return _view("direct", [], [], [], {})
        outcome = await handled
    finally:
        logger.handlers = previous_handlers
        logger.setLevel(previous_level)
    calls: list[dict[str, JsonValue]] = [_call_view(item) for item in provider.calls]
    initial = provider.ids[0] if provider.ids else ""
    diagnostics: list[dict[str, JsonValue]] = [
        _diagnostic(item, initial) for item in capture.entries
    ]
    found: list[dict[str, JsonValue]] = (
        [_search_view(item, len(searcher.results)) for item in searcher.requests]
        if path == "file_search"
        else []
    )
    match outcome:
        case MCPEnhancedStreamingIterator():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L265-L294
            streaming: dict[str, JsonValue] = {
                "discovery_events": len(outcome.mcp_events)
            }
            return _view("streaming", calls, diagnostics, [], {"streaming": streaming})
        case ResponsesAPIResponse():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L157-L424
            return _view(path, calls, diagnostics, found, {"answer": _answer_view(outcome)})
    raise ValueError("the dispatch answer has no known type")


def run(input_value: CaseInput) -> JsonValue:
    outcome = asyncio.run(_dispatch(input_value))
    return JSON.validate_python(outcome)
