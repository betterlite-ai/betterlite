import asyncio
import importlib
import inspect
import json
import time
from collections.abc import Coroutine, Generator
from contextlib import contextmanager
from pathlib import Path
from typing import ClassVar, Final, NamedTuple, Protocol, TypeAlias, runtime_checkable

import httpx
import litellm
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

import betterlite
from betterlite._completion.arguments import SessionLike
from betterlite._endpoints import CallValue
from betterlite._native import NativeResponsesError, NativeToolCalls
from betterlite._responses import calls
from betterlite._responses.results import ResponsesAnswer
from betterlite.exceptions import APIConnectionError, AuthenticationError
from betterlite.main import UnsupportedCallArgument
from betterlite.responses.main import aresponses, aresponses_api_with_mcp, responses
from betterlite.types.responses.api_response import ResponsesAPIResponse

INPUT: Final = "hi"
COPILOT_MODEL: Final = "github_copilot/gpt-5.3-codex"
# 2100-01-01T00:00:00Z, so the seeded Copilot API key never counts as expired
COPILOT_KEY_EXPIRY: Final = 4_102_444_800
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
CONCURRENT_CALLS: Final = 2
ASYNC_DELAY: Final = 1.0
FREQUENCY_PENALTY: Final = 0.5
INTERNAL_ERROR: Final = 500
OPENAI_ENVIRONMENT: Final[tuple[str, ...]] = (
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
)


class CallRequest(TypedDict):
    timeout: float


class CallEnvelope(TypedDict):
    request: CallRequest


PAYLOAD: Final[TypeAdapter[CallEnvelope]] = TypeAdapter(CallEnvelope)


class Answer(BaseModel):
    answer: str


@runtime_checkable
class Dumpable(Protocol):
    def model_dump(self, *, exclude_none: bool = False) -> dict[str, JsonValue]: ...


CallArgument: TypeAlias = JsonValue | SessionLike


class SyncCall(Protocol):
    def __call__(self, *args: CallArgument, **kwargs: CallArgument) -> Dumpable: ...


class AsyncCall(Protocol):
    def __call__(
        self, *args: CallArgument, **kwargs: CallArgument
    ) -> Coroutine[None, None, Dumpable]: ...


class LiteLLM(Protocol):
    def __getattr__(self, name: str) -> SyncCall: ...


class LiteLLMAsync(Protocol):
    def __getattr__(self, name: str) -> AsyncCall: ...


class StatusError(Exception):
    status_code: int


class ErrorClasses(Protocol):
    def __getattr__(self, name: str) -> type[StatusError]: ...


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


async def settled(answer: ResultOrCoroutine) -> dict[str, JsonValue]:
    match answer:
        case Coroutine():
            return plain_dump(await answer)
        case object():
            return plain_dump(answer)


def litellm_dump(server_url: str, **kwargs: CallValue) -> dict[str, JsonValue]:
    answered = LITELLM.responses(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY, **kwargs
    )
    return answered.model_dump(exclude_none=True)


async def litellm_async_dump(server_url: str) -> dict[str, JsonValue]:
    answered = await LITELLM_ASYNC.aresponses(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY,
    )
    return answered.model_dump(exclude_none=True)


class GlobalsSnapshot(NamedTuple):
    ours: tuple[str | None, str | None, str | None, bool]
    theirs: tuple[str | None, str | None, str | None, bool]


def capture_module_globals() -> GlobalsSnapshot:
    ours = (
        betterlite.api_key,
        betterlite.api_base,
        betterlite.openai_key,
        betterlite.drop_params,
    )
    theirs = (litellm.api_key, litellm.api_base, litellm.openai_key, litellm.drop_params)
    return GlobalsSnapshot(ours, theirs)


def restore_module_globals(snapshot: GlobalsSnapshot) -> None:
    betterlite.api_key, betterlite.api_base, betterlite.openai_key, betterlite.drop_params = (
        snapshot.ours
    )
    litellm.api_key, litellm.api_base, litellm.openai_key, litellm.drop_params = snapshot.theirs


# the module globals both packages read at call time; the test unsets the environment's copies
def pin_module_globals(server_url: str, api_key: str | None, openai_key: str | None) -> None:
    betterlite.api_key = api_key
    betterlite.api_base = server_url
    betterlite.openai_key = openai_key
    betterlite.drop_params = True
    litellm.api_key = api_key
    litellm.api_base = server_url
    litellm.openai_key = openai_key
    litellm.drop_params = True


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
        reference = litellm_dump(server.url)
    assert ours == reference
    assert ours_call["path"] == RESPONSES_PATH
    assert ours_call["body"].get("model") == GOOD_MODEL
    assert header_of(ours_call, "Authorization") == f"Bearer {GOOD_KEY}"


def test_plain_globals_reach_the_request(  # ast-grep-ignore: no-long-names
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    for name in OPENAI_ENVIRONMENT:
        monkeypatch.delenv(name, raising=False)
    snapshot = capture_module_globals()
    with ResponsesServer() as server:
        pin_module_globals(server.url, GOOD_KEY, None)
        try:
            ours = plain_dump(
                responses(input=INPUT, model=GOOD_MODEL, frequency_penalty=FREQUENCY_PENALTY)
            )
            ours_call = server.calls[-1]
            reference = LITELLM.responses(
                input=INPUT, model=GOOD_MODEL, frequency_penalty=FREQUENCY_PENALTY
            ).model_dump(exclude_none=True)
            reference_call = server.calls[-1]
        finally:
            restore_module_globals(snapshot)
    assert ours == reference
    assert ours_call["path"] == reference_call["path"] == RESPONSES_PATH
    assert header_of(ours_call, "Authorization") == f"Bearer {GOOD_KEY}"
    assert header_of(reference_call, "Authorization") == f"Bearer {GOOD_KEY}"
    assert "frequency_penalty" not in ours_call["body"]
    assert "frequency_penalty" not in reference_call["body"]
    assert "drop_params" not in ours_call["body"]


async def globals_answers() -> list[dict[str, JsonValue]]:
    ours = await aresponses(input=INPUT, model=GOOD_MODEL)
    reference = await LITELLM_ASYNC.aresponses(input=INPUT, model=GOOD_MODEL)
    return [plain_dump(ours), reference.model_dump(exclude_none=True)]


def test_async_globals_reach(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in OPENAI_ENVIRONMENT:
        monkeypatch.delenv(name, raising=False)
    snapshot = capture_module_globals()
    with ResponsesServer() as server:
        pin_module_globals(server.url, None, GOOD_KEY)
        try:
            answers = asyncio.run(globals_answers())
            ours_call, reference_call = server.calls[-2], server.calls[-1]
        finally:
            restore_module_globals(snapshot)
    assert answers[0] == answers[1]
    assert ours_call["path"] == reference_call["path"] == RESPONSES_PATH
    assert header_of(ours_call, "Authorization") == f"Bearer {GOOD_KEY}"
    assert header_of(reference_call, "Authorization") == f"Bearer {GOOD_KEY}"


def test_plain_stamps_the_provider() -> None:
    with ResponsesServer() as server:
        answered = responses(
            input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY
        )
    match answered:
        case ResponsesAPIResponse():
            provider = answered._hidden_params.get("custom_llm_provider")  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1442-L1449
            assert provider == "openai"
        case object():
            raise AssertionError("the call answered with no response")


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
        reference = litellm_dump(server.url, **OPTIONAL)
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


async def concurrent_answers(server_url: str) -> list[dict[str, JsonValue]]:
    answers = await asyncio.gather(
        *[
            aresponses(
                input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY
            )
            for _ in range(CONCURRENT_CALLS)
        ]
    )
    return [plain_dump(answer) for answer in answers]


def test_async_calls_overlap() -> None:
    with ResponsesServer() as server:
        server.delay = ASYNC_DELAY
        started = time.monotonic()
        answers = asyncio.run(concurrent_answers(server.url))
        elapsed = time.monotonic() - started
    assert server.max_active == CONCURRENT_CALLS
    assert elapsed < ASYNC_DELAY * CONCURRENT_CALLS
    assert len(answers) == CONCURRENT_CALLS
    assert answers[0] == answers[1]


def test_text_format_matches_ref() -> None:
    with ResponsesServer() as server:
        ours = plain_dump(
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                text_format=Answer,
            )
        )
        ours_text = server.calls[-1]["body"].get("text")
        reference = litellm_dump(server.url, text_format=Answer)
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
        reference = litellm_dump(server.url, timeout=timeout)
    assert ours == reference


class RecordedCallError(Exception): ...


class RecordingSession:
    payloads: ClassVar[list[str]] = []

    def __init__(self, _settings: str, _tool_calls: NativeToolCalls) -> None:
        pass

    def responses(self, payload: str, _blobs: list[bytes]) -> tuple[str, str]:
        self.payloads.append(payload)
        raise RecordedCallError

    async def aresponses(self, payload: str, _blobs: list[bytes]) -> tuple[str, str]:
        self.payloads.append(payload)
        await asyncio.sleep(0)
        raise RecordedCallError

    async def aresponses_api_with_mcp(
        self, payload: str, _blobs: list[bytes]
    ) -> tuple[str, str]:
        self.payloads.append(payload)
        await asyncio.sleep(0)
        raise RecordedCallError


def test_timeout_reaches_rust(monkeypatch: pytest.MonkeyPatch) -> None:
    timeout = httpx.Timeout(READ_SECONDS, connect=CONNECT_SECONDS)
    RecordingSession.payloads.clear()
    # ast-grep-ignore: no-string-mocking
    monkeypatch.setattr(calls, "NativeResponsesSession", RecordingSession)
    with pytest.raises(RecordedCallError):
        responses(input=INPUT, model=GOOD_MODEL, timeout=timeout)
    envelope = PAYLOAD.validate_json(RecordingSession.payloads[0])
    assert envelope["request"]["timeout"] == READ_SECONDS


async def async_timeout_payloads() -> list[str]:
    timeout = httpx.Timeout(READ_SECONDS, connect=CONNECT_SECONDS)
    RecordingSession.payloads.clear()
    with pytest.raises(RecordedCallError):
        await aresponses(input=INPUT, model=GOOD_MODEL, timeout=timeout)
    with pytest.raises(RecordedCallError):
        await aresponses_api_with_mcp(input=INPUT, model=GOOD_MODEL, timeout=timeout)
    return list(RecordingSession.payloads)


def test_async_timeout_reaches(monkeypatch: pytest.MonkeyPatch) -> None:
    # ast-grep-ignore: no-string-mocking
    monkeypatch.setattr(calls, "NativeResponsesSession", RecordingSession)
    payloads = asyncio.run(async_timeout_payloads())
    direct = PAYLOAD.validate_json(payloads[0])
    with_mcp = PAYLOAD.validate_json(payloads[1])
    assert direct["request"]["timeout"] == READ_SECONDS
    assert with_mcp["request"]["timeout"] == READ_SECONDS


def test_trusted_flags_match_ref() -> None:
    with ResponsesServer() as server:
        ours = plain_dump(
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                _skip_mcp_handler=True, _require_encrypted_task_support=True,
            )
        )
        ours_call = server.calls[-1]
        reference = litellm_dump(
            server.url,
            _skip_mcp_handler=True,
            _require_encrypted_task_support=True,
        )
        reference_call = server.calls[-1]
    assert ours == reference
    assert ours_call["path"] == reference_call["path"] == RESPONSES_PATH
    for name in TRUSTED_NAMES:
        assert name not in ours_call["body"]


def test_trusted_encrypted_refused() -> None:
    with ResponsesServer() as server:
        with pytest.raises(APIConnectionError) as ours_caught:
            responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                _require_encrypted_task_support=True, use_chat_completions_api=True,
            )
        ours_calls = list(server.calls)
        del server.calls[:]
        with pytest.raises(LITELLM_ERRORS.APIConnectionError) as reference_caught:
            LITELLM.responses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                _require_encrypted_task_support=True, use_chat_completions_api=True,
            )
        reference_calls = list(server.calls)
    ours_error = ours_caught.value
    reference_error = reference_caught.value
    assert type(ours_error).__name__ == type(reference_error).__name__
    assert ours_error.status_code == INTERNAL_ERROR
    assert reference_error.status_code == INTERNAL_ERROR
    assert ours_calls == []
    assert reference_calls == []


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


def test_plain_copilot_responses_path(  # ast-grep-ignore: no-long-names
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    token_dir = tmp_path / "copilot"
    token_dir.mkdir()
    record: dict[str, JsonValue] = {"token": GOOD_KEY, "expires_at": COPILOT_KEY_EXPIRY}
    (token_dir / "api-key.json").write_text(json.dumps(record))
    monkeypatch.setenv("GITHUB_COPILOT_TOKEN_DIR", str(token_dir))
    with ResponsesServer() as server:
        plain_dump(
            responses(
                input=INPUT, model=COPILOT_MODEL, api_base=server.url, api_key=GOOD_KEY,
            )
        )
        ours_calls = list(server.calls)
        del server.calls[:]
        LITELLM.responses(
            input=INPUT, model=COPILOT_MODEL, api_base=server.url, api_key=GOOD_KEY,
        ).model_dump(exclude_none=True)
        reference_calls = list(server.calls)
    assert [call["path"] for call in ours_calls] == [RESPONSES_PATH]
    assert [call["path"] for call in reference_calls] == [RESPONSES_PATH]
    assert header_of(ours_calls[0], "Authorization") == f"Bearer {GOOD_KEY}"


@contextmanager
def pinned_globals(
    monkeypatch: pytest.MonkeyPatch, api_key: str | None, openai_key: str | None
) -> Generator[ResponsesServer, None, None]:
    for name in OPENAI_ENVIRONMENT:
        monkeypatch.delenv(name, raising=False)
    snapshot = capture_module_globals()
    with ResponsesServer() as server:
        pin_module_globals(server.url, api_key, openai_key)
        try:
            yield server
        finally:
            restore_module_globals(snapshot)


def test_trusted_chat_globals(monkeypatch: pytest.MonkeyPatch) -> None:
    with pinned_globals(monkeypatch, GOOD_KEY, None) as server:
        responses(input=INPUT, model=GOOD_MODEL, use_chat_completions_api=True)
        LITELLM.responses(input=INPUT, model=GOOD_MODEL, use_chat_completions_api=True)
    assert [call["path"] for call in server.calls] == [CHAT_PATH, CHAT_PATH]
    for recorded in server.calls:
        assert header_of(recorded, "Authorization") == f"Bearer {GOOD_KEY}"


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
    answered = await LITELLM_ASYNC.aresponses_api_with_mcp(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY,
    )
    return answered.model_dump(exclude_none=True)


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
    item_type = item.get("type")
    if item_type is None:
        raise AssertionError("the output item carries no type")
    content = item.get("content")
    if item_type == "file_search_call":
        return (item_type, item.get("queries"))
    if content is None or not content:
        return (item_type, None)
    return (item_type, content[0].get("text"))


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
        answered = asyncio.run(
            LITELLM_ASYNC.aresponses(
                input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                tools=[FILE_SEARCH_TOOL], use_chat_completions_api=True,
            )
        )
        reference = answered.model_dump(exclude_none=True)
        reference_calls = list(server.calls)
    assert len(ours_calls) == FILE_SEARCH_REQUESTS
    assert len(reference_calls) == FILE_SEARCH_REQUESTS
    assert [call["path"] for call in ours_calls] == [call["path"] for call in reference_calls]
    assert ours_calls[1]["body"] == reference_calls[1]["body"]
    assert ours_calls[1]["path"].endswith("/search")
    assert chat_tool_names(ours_calls[0]["body"]) == chat_tool_names(reference_calls[0]["body"])
    assert output_rows(ours) == output_rows(reference)
