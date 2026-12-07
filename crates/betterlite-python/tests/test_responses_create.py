import asyncio
import importlib
import inspect
from collections.abc import Coroutine
from typing import Final, Protocol, TypeAlias, runtime_checkable

import httpx
import pytest
from pydantic import BaseModel, JsonValue, TypeAdapter
from responses_server import (
    BAD_KEY,
    CHAT_PATH,
    GOOD_KEY,
    GOOD_MODEL,
    RESPONSES_PATH,
    ResponsesServer,
    header_of,
)
from typing_extensions import TypedDict

from betterlite._completion.arguments import SessionLike
from betterlite._native import NativeResponsesError
from betterlite._responses.results import ResponsesAnswer
from betterlite.exceptions import AuthenticationError
from betterlite.main import UnsupportedCallArgument
from betterlite.responses.main import aresponses, aresponses_api_with_mcp, responses
from betterlite.types.responses.api_response import ResponsesAPIResponse

INPUT: Final = "hi"
READ_SECONDS: Final = 1.5
CONNECT_SECONDS: Final = 0.5
UNAUTHORIZED: Final = 401
FILE_SEARCH_REQUESTS: Final = 3
FILE_SEARCH_TOOL: Final[dict[str, JsonValue]] = {
    "type": "file_search",
    "vector_store_ids": ["vs-1"],
}
OPTIONAL: Final[dict[str, JsonValue]] = {
    "instructions": "be brief",
    "max_output_tokens": 16,
    "metadata": {"trace": "1"},
    "parallel_tool_calls": True,
    "store": True,
    "temperature": 0.5,
    "top_p": 0.9,
    "user": "u1",
}
TRUSTED_NAMES: Final[tuple[str, ...]] = (
    "_skip_mcp_handler",
    "_require_encrypted_task_support",
    "use_chat_completions_api",
)


class Answer(BaseModel):
    answer: str


@runtime_checkable
class Dumpable(Protocol):
    def model_dump(self, *, exclude_none: bool = False) -> dict[str, JsonValue]: ...


CallArgument: TypeAlias = JsonValue | SessionLike


class SyncCall(Protocol):
    def __call__(self, *args: CallArgument, **kwargs: CallArgument) -> JsonValue: ...


class AsyncCall(Protocol):
    def __call__(
        self, *args: CallArgument, **kwargs: CallArgument
    ) -> Coroutine[None, None, JsonValue]: ...


class LiteLLM(Protocol):
    def __getattr__(self, name: str) -> SyncCall: ...


class LiteLLMAsync(Protocol):
    def __getattr__(self, name: str) -> AsyncCall: ...


class ErrorClasses(Protocol):
    def __getattr__(self, name: str) -> type[Exception]: ...


class DefaultView(Protocol):
    @property
    def default(self) -> JsonValue: ...


LITELLM: LiteLLM = importlib.import_module("litellm")
LITELLM_ASYNC: LiteLLMAsync = importlib.import_module("litellm")
LITELLM_ERRORS: ErrorClasses = importlib.import_module("litellm")
ResultOrCoroutine: TypeAlias = ResponsesAnswer | Coroutine[None, None, ResponsesAnswer]


def plain_dump(answer: ResultOrCoroutine) -> dict[str, JsonValue]:
    match answer:
        case Dumpable():
            return answer.model_dump(exclude_none=True)
        case object():
            raise AssertionError("the call answered with a coroutine or a stream")


def reference_dump(result: object) -> dict[str, JsonValue]:
    match result:
        case Dumpable():
            return result.model_dump(exclude_none=True)
        case object():
            raise AssertionError("the reference call answered with no response")


async def settled(answer: ResultOrCoroutine) -> dict[str, JsonValue]:
    match answer:
        case Coroutine():
            return plain_dump(await answer)
        case object():
            return plain_dump(answer)


async def litellm_async_dump(server_url: str) -> dict[str, JsonValue]:
    answered: JsonValue = await LITELLM_ASYNC.aresponses(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY,
    )
    return reference_dump(answered)


def parameter_rows(signature: inspect.Signature) -> list[tuple[str, str, str]]:
    rows: list[tuple[str, str, str]] = []
    for parameter in signature.parameters.values():
        default: DefaultView = parameter
        rows.append((parameter.name, parameter.kind.name, repr(default.default)))
    return rows


def test_signature_matches_litellm() -> None:
    assert parameter_rows(inspect.signature(responses)) == parameter_rows(
        inspect.signature(LITELLM.responses)
    )
    assert parameter_rows(inspect.signature(aresponses)) == parameter_rows(
        inspect.signature(LITELLM.aresponses)
    )
    assert parameter_rows(inspect.signature(aresponses_api_with_mcp)) == parameter_rows(
        inspect.signature(LITELLM.aresponses_api_with_mcp)
    )
    assert inspect.iscoroutinefunction(aresponses)
    assert inspect.iscoroutinefunction(aresponses_api_with_mcp)
    assert not inspect.iscoroutinefunction(responses)


def test_plain_matches_litellm() -> None:
    with ResponsesServer() as server:
        ours = plain_dump(
            responses(input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY)
        )
        ours_call = server.calls[-1]
        reference = reference_dump(
            LITELLM.responses(input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY)
        )
    assert ours == reference
    assert ours_call["path"] == RESPONSES_PATH
    assert ours_call["body"].get("model") == GOOD_MODEL
    assert header_of(ours_call, "Authorization") == f"Bearer {GOOD_KEY}"


def test_plain_stamps_the_provider() -> None:
    with ResponsesServer() as server:
        answered = responses(
            input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY
        )
    assert isinstance(answered, ResponsesAPIResponse)
    provider = answered._hidden_params.get("custom_llm_provider")  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1442-L1449
    assert provider == "openai"


def test_optional_logging_drop() -> None:
    with ResponsesServer() as server:
        answered = plain_dump(
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                litellm_logging_obj=object(),
            )
        )
        body = server.calls[-1]["body"]
    assert body.get("litellm_logging_obj") is None
    assert answered["model"] == GOOD_MODEL


def test_optional_args_match_ref() -> None:
    with ResponsesServer() as server:
        ours = plain_dump(
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                **OPTIONAL,
            )
        )
        ours_body = server.calls[-1]["body"]
        reference = reference_dump(
            LITELLM.responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                **OPTIONAL,
            )
        )
        reference_body = server.calls[-1]["body"]
    assert ours == reference
    for name in OPTIONAL:
        assert ours_body.get(name) == reference_body.get(name)


async def awaited_answers(server_url: str) -> list[dict[str, JsonValue]]:
    direct = await aresponses(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY
    )
    flagged: ResultOrCoroutine = responses(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY, aresponses=True
    )
    assert inspect.isawaitable(flagged)
    return [plain_dump(direct), await settled(flagged)]


def test_async_matches_litellm() -> None:
    with ResponsesServer() as server:
        ours = asyncio.run(awaited_answers(server.url))
        reference = asyncio.run(litellm_async_dump(server.url))
    for answer in ours:
        assert answer == reference


def test_text_format_matches_ref() -> None:
    with ResponsesServer() as server:
        ours = plain_dump(
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                text_format=Answer,
            )
        )
        ours_text = server.calls[-1]["body"].get("text")
        reference = reference_dump(
            LITELLM.responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                text_format=Answer,
            )
        )
        reference_text = server.calls[-1]["body"].get("text")
    assert ours == reference
    assert ours_text is not None
    assert ours_text == reference_text


def test_timeout_is_accepted() -> None:
    timeout = httpx.Timeout(READ_SECONDS, connect=CONNECT_SECONDS)
    with ResponsesServer() as server:
        ours = plain_dump(
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                timeout=timeout,
            )
        )
        reference = reference_dump(
            LITELLM.responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                timeout=timeout,
            )
        )
    assert ours == reference


def test_trusted_flags_match_ref() -> None:
    with ResponsesServer() as server:
        ours = plain_dump(
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                _skip_mcp_handler=True, _require_encrypted_task_support=True,
            )
        )
        ours_call = server.calls[-1]
        reference = reference_dump(
            LITELLM.responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                _skip_mcp_handler=True, _require_encrypted_task_support=True,
            )
        )
        reference_call = server.calls[-1]
    assert ours == reference
    assert ours_call["path"] == reference_call["path"] == RESPONSES_PATH
    for name in TRUSTED_NAMES:
        assert name not in ours_call["body"]


def test_trusted_chat_route() -> None:
    with ResponsesServer() as server:
        responses(
            input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
            use_chat_completions_api=True,
        )
        ours_path = server.calls[-1]["path"]
        LITELLM.responses(
            input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
            use_chat_completions_api=True,
        )
        reference_path = server.calls[-1]["path"]
    assert ours_path == CHAT_PATH
    assert ours_path == reference_path


def test_client_is_refused() -> None:
    with pytest.raises(UnsupportedCallArgument) as client_caught:
        responses(input=INPUT, model=GOOD_MODEL, client=object())
    assert client_caught.value.argument == "client"
    with pytest.raises(UnsupportedCallArgument) as session_caught:
        responses(input=INPUT, model=GOOD_MODEL, shared_session=object())
    assert session_caught.value.argument == "shared_session"


def test_error_raises_auth_error() -> None:
    with ResponsesServer() as server, pytest.raises(AuthenticationError) as ours_caught:
        responses(input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=BAD_KEY)
    ours = ours_caught.value
    assert ours.status_code == UNAUTHORIZED
    match ours.__cause__:
        case NativeResponsesError():
            pass
        case object():
            raise AssertionError("the error does not carry the native error as its cause")
    with ResponsesServer() as server, pytest.raises(
        LITELLM_ERRORS.AuthenticationError
    ) as reference_caught:
        LITELLM.responses(input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=BAD_KEY)
    reference = reference_caught.value
    assert type(ours).__name__ == type(reference).__name__


async def mcp_answers(server_url: str) -> list[dict[str, JsonValue]]:
    direct = await aresponses(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY
    )
    with_mcp = await aresponses_api_with_mcp(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY
    )
    return [plain_dump(direct), plain_dump(with_mcp)]


async def litellm_mcp_answers(server_url: str) -> dict[str, JsonValue]:
    answered: JsonValue = await LITELLM_ASYNC.aresponses_api_with_mcp(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY,
    )
    return reference_dump(answered)


def test_mcp_matches_aresponses() -> None:
    with ResponsesServer() as server:
        ours = asyncio.run(mcp_answers(server.url))
        reference = asyncio.run(litellm_mcp_answers(server.url))
    assert ours[0] == ours[1]
    assert ours[1] == reference


class FunctionView(TypedDict):
    name: str


class ToolView(TypedDict):
    function: FunctionView


class ChatView(TypedDict, total=False):
    model: str
    tools: list[ToolView]


class ContentPartView(TypedDict, total=False):
    type: str
    text: str


class OutputItemView(TypedDict, total=False):
    type: str
    queries: JsonValue
    content: list[ContentPartView]


class OutputView(TypedDict):
    output: list[OutputItemView]


CHAT_VIEW: Final[TypeAdapter[ChatView]] = TypeAdapter(ChatView)
OUTPUT_VIEW: Final[TypeAdapter[OutputView]] = TypeAdapter(OutputView)


def chat_tool_names(body: dict[str, JsonValue]) -> list[str]:
    view = CHAT_VIEW.validate_python(body)
    tools = view.get("tools")
    if tools is None:
        return []
    return [tool["function"]["name"] for tool in tools]


def item_row(item: OutputItemView) -> tuple[str, JsonValue]:
    content = item.get("content")
    if item["type"] == "file_search_call":
        return (item["type"], item.get("queries"))
    if content is None or not content:
        return (item["type"], None)
    return (item["type"], content[0].get("text"))


def output_rows(dump: dict[str, JsonValue]) -> list[tuple[str, JsonValue]]:
    view = OUTPUT_VIEW.validate_python(dump)
    return [item_row(item) for item in view["output"]]


def test_file_search_matches_ref(monkeypatch: pytest.MonkeyPatch) -> None:
    with ResponsesServer() as server:
        monkeypatch.setenv("OPENAI_API_BASE", server.url)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        ours = plain_dump(
            asyncio.run(
                aresponses(
                    input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                    tools=[FILE_SEARCH_TOOL], use_chat_completions_api=True,
                )
            )
        )
        ours_calls = list(server.calls)
        del server.calls[:]
        answered: JsonValue = asyncio.run(
            LITELLM_ASYNC.aresponses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                tools=[FILE_SEARCH_TOOL], use_chat_completions_api=True,
            )
        )
        reference = reference_dump(answered)
        reference_calls = list(server.calls)
    assert len(ours_calls) == FILE_SEARCH_REQUESTS
    assert len(reference_calls) == FILE_SEARCH_REQUESTS
    assert [call["path"] for call in ours_calls] == [call["path"] for call in reference_calls]
    assert ours_calls[1]["body"] == reference_calls[1]["body"]
    assert ours_calls[1]["path"].endswith("/search")
    assert chat_tool_names(ours_calls[0]["body"]) == chat_tool_names(reference_calls[0]["body"])
    assert output_rows(ours) == output_rows(reference)
