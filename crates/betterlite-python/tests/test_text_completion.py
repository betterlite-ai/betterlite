import asyncio
import importlib
import inspect
import json
import threading
from collections.abc import Iterator
from contextlib import closing, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import ClassVar, Final, Protocol, TypeAlias, TypeVar

import pytest
from pydantic import InstanceOf, JsonValue, TypeAdapter
from typing_extensions import TypedDict

import betterlite
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._settings.env import env_settings
from betterlite._text import TextCompletionStreamWrapper
from betterlite.exceptions import (
    APIConnectionError,
    AuthenticationError,
    BadRequestError,
    InternalServerError,
    RateLimitError,
    Timeout,
    UnsupportedParamsError,
)
from betterlite.main import atext_completion, text_completion
from betterlite.types.utils import TextCompletionResponse

HOST: Final = "127.0.0.1"
OK: Final = 200
UNAUTHORIZED: Final = 401
GOOD_KEY: Final = "sk-test"
BAD_KEY: Final = "bad-key"
TEXT_MODEL: Final = "gpt-3.5-turbo-instruct"
CHAT_MODEL: Final = "gpt-4o"
TEXT_PROVIDER: Final = "text-completion-openai"
API_BASE_PATH: Final = "/v1"
TEXT_PATH: Final = "/v1/completions"
CHAT_PATH: Final = "/v1/chat/completions"
JSON_TYPE: Final = "application/json"
SSE_TYPE: Final = "text/event-stream"
CREATED: Final = 1700000000
COMPLETION_ID: Final = "cmpl-1"
CHAT_ID: Final = "chatcmpl-1"
CHAT_ANSWER: Final = "chat answer"
FINISH_REASON: Final = "stop"
STREAM_PARTS: Final = ("a", "b", "c")
TOKENS_TEXT: Final = "tokens"
MOCK_TEXT: Final = "mocked"
MOCK_DEFAULT: Final = "This is a mock request"
MOCK_TOOL_CALLS: Final[list[dict[str, JsonValue]]] = [
    {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{}"}},
]
UNKNOWN_PATH: Final = "the server received a path no test expects"
AUTH_TEXT: Final = "Incorrect API key provided: bad-key"
PROMPT_TOKENS: Final = 2
COMPLETION_TOKENS: Final = 1
TOTAL_TOKENS: Final = 3
BEST_OF: Final = 2
MAX_TOKENS: Final = 5
TEMPERATURE: Final = 0.2
TOP_P: Final = 0.9
CHAT_TEMPERATURE: Final = 0.1
BAD_REQUEST: Final = 400
CONNECTION_STATUS: Final = 500
RATE_LIMITED: Final = 429
TOGETHER_MODEL: Final = "together_ai/model"
OPENAI_TEXT: Final = f"openai/{TEXT_MODEL}"
TIMEOUT_STATUS: Final = 408
USAGE: Final[dict[str, JsonValue]] = {
    "prompt_tokens": PROMPT_TOKENS,
    "completion_tokens": COMPLETION_TOKENS,
    "total_tokens": TOTAL_TOKENS,
}
AUTH_BODY: Final[dict[str, JsonValue]] = {
    "error": {
        "message": AUTH_TEXT,
        "type": "invalid_request_error",
        "param": None,
        "code": "invalid_api_key",
    }
}

BODY: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


class RecordedCall(TypedDict):
    path: str
    headers: dict[str, str]
    body: dict[str, JsonValue]


class ChoiceView(TypedDict):
    index: int
    text: str | None
    finish_reason: str | None


class UsageView(TypedDict):
    prompt_tokens: int
    completion_tokens: int
    total_tokens: int


class ResponseView(TypedDict):
    object: str
    model: str | None
    choices: list[ChoiceView]
    usage: UsageView | None


VIEW: Final[TypeAdapter[ResponseView]] = TypeAdapter(ResponseView)
STREAM: Final[TypeAdapter[TextCompletionStreamWrapper]] = TypeAdapter(
    InstanceOf[TextCompletionStreamWrapper]
)


class ReferenceCall(Protocol):
    def __call__(self, *args: JsonValue, **kwargs: JsonValue) -> JsonValue: ...


class ReferenceModule(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall: ...


class DefaultView(Protocol):
    @property
    def default(self) -> JsonValue: ...


REFERENCE: ReferenceModule = importlib.import_module("litellm")


def parameter_rows(signature: inspect.Signature) -> list[tuple[str, str, str]]:
    rows: list[tuple[str, str, str]] = []
    for parameter in signature.parameters.values():
        default: DefaultView = parameter
        rows.append((parameter.name, parameter.kind.name, repr(default.default)))
    return rows


def one_text(value: JsonValue) -> str:
    match value:
        case str():
            return value
        case object():
            return ""


def is_token(value: JsonValue) -> bool:
    match value:
        case int():
            return True
        case str() | float() | None | list() | dict():
            return False


def is_token_list(value: JsonValue) -> bool:
    match value:
        case [first, *_] if is_token(first):
            return True
        case bool() | int() | float() | str() | None | list() | dict():
            return False


def list_prompts(items: list[JsonValue]) -> list[str]:
    match items:
        case []:
            return []
        case [first, *_] if is_token(first) or is_token_list(first):
            return [TOKENS_TEXT]
        case [*_]:
            return [one_text(item) for item in items]


# the prompt as the wire carries it: a string, one per prompt, or one token prompt
def prompt_texts(value: JsonValue) -> list[str]:
    match value:
        case str():
            return [value]
        case list():
            return list_prompts(value)
        case bool() | int() | float() | None | dict():
            return []


def text_frame(index: int, text: str, finish_reason: str | None) -> dict[str, JsonValue]:
    choice: dict[str, JsonValue] = {
        "index": index,
        "text": text,
        "finish_reason": finish_reason,
        "logprobs": None,
    }
    return {
        "id": COMPLETION_ID,
        "object": "text_completion",
        "created": CREATED,
        "model": TEXT_MODEL,
        "choices": [choice],
    }


def usage_frame() -> dict[str, JsonValue]:
    return {
        "id": COMPLETION_ID,
        "object": "text_completion",
        "created": CREATED,
        "model": TEXT_MODEL,
        "choices": [],
        "usage": USAGE,
    }


def chat_frame(content: str | None, finish_reason: str | None) -> dict[str, JsonValue]:
    delta: dict[str, JsonValue] = {} if content is None else {"content": content}
    choice: dict[str, JsonValue] = {
        "index": 0,
        "delta": delta,
        "finish_reason": finish_reason,
    }
    return {
        "id": CHAT_ID,
        "object": "chat.completion.chunk",
        "created": CREATED,
        "model": CHAT_MODEL,
        "choices": [choice],
    }


class TextServer(ThreadingHTTPServer):
    daemon_threads = True
    calls: list[RecordedCall]

    # events replace the streamed answer, so a test can end a stream with an SSE error
    def __init__(self, events: list[dict[str, JsonValue]] | None = None) -> None:
        super().__init__((HOST, 0), TextHandler)
        self.calls = []
        self.events = events
        TextHandler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}{API_BASE_PATH}"

    def record(self, path: str, headers: dict[str, str], body: dict[str, JsonValue]) -> None:
        self.calls.append({"path": path, "headers": headers, "body": body})

    def close(self) -> None:
        self.shutdown()
        self.server_close()
        self.thread.join()


class TextHandler(BaseHTTPRequestHandler):
    owner: ClassVar[TextServer]

    def do_POST(self) -> None:
        declared = self.headers.get("Content-Length")
        raw = b"{}" if declared is None else self.rfile.read(int(declared))
        body = BODY.validate_json(raw)
        self.owner.record(self.path, dict(self.headers.items()), body)
        if self.headers.get("Authorization") != f"Bearer {GOOD_KEY}":
            self.reply(UNAUTHORIZED, AUTH_BODY)
            return
        if self.path in {TEXT_PATH, "/v1/fim/completions"}:
            self.text_answer(body)
            return
        if self.path == CHAT_PATH:
            self.chat_answer(body)
            return
        raise AssertionError(UNKNOWN_PATH)

    def text_answer(self, body: dict[str, JsonValue]) -> None:
        prompts = prompt_texts(body.get("prompt"))
        events = self.owner.events
        if body.get("stream") is True and events is not None:
            self.start_stream()
            for event in events:
                self.frame(event)
            return
        if body.get("stream") is True:
            self.text_stream(prompts)
            return
        choices: list[JsonValue] = [
            {
                "index": index,
                "text": f"done {prompt}",
                "finish_reason": FINISH_REASON,
                "logprobs": None,
            }
            for index, prompt in enumerate(prompts)
        ]
        payload: dict[str, JsonValue] = {
            "id": COMPLETION_ID,
            "object": "text_completion",
            "created": CREATED,
            "model": TEXT_MODEL,
            "choices": choices,
            "usage": USAGE,
        }
        self.reply(OK, payload)

    def chat_answer(self, body: dict[str, JsonValue]) -> None:
        if body.get("stream") is True:
            self.chat_stream()
            return
        message: dict[str, JsonValue] = {"role": "assistant", "content": CHAT_ANSWER}
        choice: dict[str, JsonValue] = {
            "index": 0,
            "message": message,
            "finish_reason": FINISH_REASON,
        }
        payload: dict[str, JsonValue] = {
            "id": CHAT_ID,
            "object": "chat.completion",
            "created": CREATED,
            "model": CHAT_MODEL,
            "choices": [choice],
            "usage": USAGE,
        }
        self.reply(OK, payload)

    def text_stream(self, prompts: list[str]) -> None:
        self.start_stream()
        for index, prompt in enumerate(prompts):
            for part in STREAM_PARTS:
                self.frame(text_frame(index, f"{prompt} {part}", None))
            self.frame(text_frame(index, "", FINISH_REASON))
        self.frame(usage_frame())
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def chat_stream(self) -> None:
        self.start_stream()
        for part in STREAM_PARTS:
            self.frame(chat_frame(part, None))
        self.frame(chat_frame(None, FINISH_REASON))
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def start_stream(self) -> None:
        self.send_response(OK)
        self.send_header("Content-Type", SSE_TYPE)
        self.end_headers()

    def frame(self, payload: dict[str, JsonValue]) -> None:
        self.wfile.write(f"data: {json.dumps(payload)}\n\n".encode())
        self.wfile.flush()

    def reply(self, status: int, payload: dict[str, JsonValue]) -> None:
        encoded = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", JSON_TYPE)
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


def header_of(call: RecordedCall, name: str) -> str | None:
    lowered = name.lower()
    for header, value in call["headers"].items():
        if header.lower() == lowered:
            return value
    return None


def view_of(response: TextCompletionResponse) -> ResponseView:
    dumped = response.model_dump()
    return VIEW.validate_python(dumped)


def answer_of(
    outcome: TextCompletionResponse | TextCompletionStreamWrapper,
) -> TextCompletionResponse:
    match outcome:
        case TextCompletionResponse():
            return outcome
        case TextCompletionStreamWrapper():
            raise AssertionError("a buffered call answered a stream")


def chunk_views(stream: TextCompletionStreamWrapper) -> list[ResponseView]:
    chunks = [chunk.model_dump() for chunk in stream]
    return [VIEW.validate_python(chunk) for chunk in chunks]


def first_choice(view: ResponseView) -> ChoiceView:
    choices = view.get("choices")
    assert choices is not None
    return choices[0]


async def async_texts_of(stream: TextCompletionStreamWrapper) -> list[ResponseView]:
    chunks = [chunk.model_dump() async for chunk in stream]
    return [VIEW.validate_python(chunk) for chunk in chunks]


# one server and one recorded call per request: the answer arrives as the kind the call asked for
def requested(
    prompt: JsonValue,
    model: str = TEXT_MODEL,
    provider: str | None = None,
    *,
    stream: bool | None = None,
    options: dict[str, JsonValue] | None = None,
) -> tuple[list[ResponseView], RecordedCall]:
    with closing(TextServer()) as server:
        outcome = text_completion(
            model=model,
            prompt=prompt,
            custom_llm_provider=provider,
            stream=stream,
            stream_options=options,
            api_base=server.url,
            api_key=GOOD_KEY,
        )
        call = server.calls[-1]
    if stream is True:
        return chunk_views(STREAM.validate_python(outcome)), call
    return [view_of(answer_of(outcome))], call


async def async_requested(prompt: str) -> list[ResponseView]:
    with closing(TextServer()) as server:
        outcome = await atext_completion(
            model=TEXT_MODEL,
            prompt=prompt,
            stream=True,
            api_base=server.url,
            api_key=GOOD_KEY,
        )
    return await async_texts_of(STREAM.validate_python(outcome))


def test_signature_matches_litellm() -> None:
    assert parameter_rows(inspect.signature(text_completion)) == parameter_rows(
        inspect.signature(REFERENCE.text_completion)
    )
    assert parameter_rows(inspect.signature(atext_completion)) == parameter_rows(
        inspect.signature(REFERENCE.atext_completion)
    )
    assert not inspect.iscoroutinefunction(text_completion)
    assert inspect.iscoroutinefunction(atext_completion)


@pytest.mark.parametrize(
    ("given", "sent", "count"),
    [
        ("hi", "hi", 1),
        (["only"], "only", 1),
        (["first", "second"], ["first", "second"], 2),
        ([1, 2], [1, 2], 1),
        ([[1, 2], [3, 4]], [[1, 2], [3, 4]], 1),
    ],
    ids=["string", "one_string_list", "strings", "tokens", "token_lists"],
)
def test_prompts_reach_the_wire(given: JsonValue, sent: JsonValue, count: int) -> None:
    views, call = requested(given)
    assert call["path"] == TEXT_PATH
    assert call["body"]["prompt"] == sent
    assert call["body"]["model"] == TEXT_MODEL
    assert header_of(call, "authorization") == f"Bearer {GOOD_KEY}"
    assert views[0]["object"] == "text_completion"
    assert [len(view["choices"]) for view in views] == [count]


def test_prompts_join_indexes() -> None:
    views, _call = requested(["first", "second"])
    choices = views[0]["choices"]
    assert [choice.get("index") for choice in choices] == [0, 1]
    assert [choice.get("text") for choice in choices] == ["done first", "done second"]


def test_prompts_parameters_reach() -> None:
    with closing(TextServer()) as server:
        outcome = text_completion(
            model=TEXT_MODEL,
            prompt="hi",
            best_of=2,
            echo=True,
            logit_bias={"50256": -100},
            logprobs=1,
            max_tokens=5,
            n=1,
            stop=["\n"],
            suffix="end",
            temperature=0.2,
            top_p=0.9,
            user="reader",
            api_base=server.url,
            api_key=GOOD_KEY,
        )
        body = server.calls[-1]["body"]
    assert body["best_of"] == BEST_OF
    assert body["echo"] is True
    assert body["logit_bias"] == {"50256": -100}
    assert body["logprobs"] == 1
    assert body["max_tokens"] == MAX_TOKENS
    assert body["n"] == 1
    assert body["stop"] == ["\n"]
    assert body["suffix"] == "end"
    assert body["temperature"] == TEMPERATURE
    assert body["top_p"] == TOP_P
    assert body["user"] == "reader"
    assert answer_of(outcome).model_dump()["object"] == "text_completion"


def test_prompts_engine_alias() -> None:
    with closing(TextServer()) as server:
        outcome = text_completion(
            engine=TEXT_MODEL, prompt="hi", api_base=server.url, api_key=GOOD_KEY,
        )
        call = server.calls[-1]
    assert call["body"]["model"] == TEXT_MODEL
    assert first_choice(view_of(answer_of(outcome)))["text"] == "done hi"


# main.py's async entry hands engine to text_completion, which reads it as the model
def test_prompts_async_engine() -> None:
    with closing(TextServer()) as server:
        outcome = asyncio.run(
            atext_completion(
                model=None, engine=TEXT_MODEL, prompt="hi", api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        call = server.calls[-1]
    assert call["path"] == TEXT_PATH
    assert call["body"]["model"] == TEXT_MODEL
    assert first_choice(view_of(answer_of(outcome)))["text"] == "done hi"


def test_prompts_text_endpoint() -> None:
    views, call = requested("hi", CHAT_MODEL, TEXT_PROVIDER)
    assert call["path"] == TEXT_PATH
    assert call["body"]["model"] == CHAT_MODEL
    assert call["body"]["prompt"] == "hi"
    assert views[0]["object"] == "text_completion"


def test_prompts_unmapped_plain() -> None:
    with pytest.raises(Exception, match="Unmapped prompt format") as caught:
        text_completion(model=TEXT_MODEL, prompt=7)
    assert caught.value.__class__ is Exception


def test_prompts_auth_error() -> None:
    server = TextServer()
    try:
        with pytest.raises(AuthenticationError) as caught:
            text_completion(
                model=TEXT_MODEL,
                prompt="hi",
                api_base=server.url,
                api_key=BAD_KEY,
            )
    finally:
        server.close()
    error = caught.value
    assert error.status_code == UNAUTHORIZED
    assert error.model == TEXT_MODEL
    assert error.llm_provider == TEXT_PROVIDER
    assert AUTH_TEXT in error.message
    cause = error.__cause__
    assert cause is not None
    assert cause.__class__.__name__ == "NativeTextError"


def test_prompts_unknown_param() -> None:
    with pytest.raises(UnsupportedParamsError) as caught:
        text_completion(model=TEXT_MODEL, prompt="hi", api_type="openai")
    assert caught.value.status_code == BAD_REQUEST
    assert "api_type" in caught.value.message


# betterlite reports a missing model as a 400 where LiteLLM's async entry raises APIConnectionError
def test_prompts_async_model_none() -> None:
    with pytest.raises(BadRequestError) as caught:
        asyncio.run(atext_completion(model=None, prompt="hi"))
    assert caught.value.status_code == BAD_REQUEST
    assert "LLM Provider NOT provided" in caught.value.message


# main.py's completion entry answers a mock before any provider runs, for a text endpoint model too
def test_prompts_mock_answer() -> None:
    with closing(TextServer()) as server:
        outcome = text_completion(
            model=TEXT_MODEL, prompt="hi", mock_response=MOCK_TEXT, api_base=server.url,
            api_key=GOOD_KEY,
        )
        assert server.calls == []
    assert first_choice(view_of(answer_of(outcome)))["text"] == MOCK_TEXT
    with closing(TextServer()) as tool_server:
        tool_outcome = text_completion(
            model=TEXT_MODEL, prompt="hi", mock_tool_calls=MOCK_TOOL_CALLS,
            api_base=tool_server.url, api_key=GOOD_KEY,
        )
        assert tool_server.calls == []
    assert first_choice(view_of(answer_of(tool_outcome)))["text"] == MOCK_DEFAULT


# a mock answers a token prompt on a text provider, where a chat provider refuses it first
def test_prompts_mock_token_prompt() -> None:
    with closing(TextServer()) as server:
        outcome = text_completion(
            model=TEXT_MODEL, prompt=[1, 2], mock_response=MOCK_TEXT, api_base=server.url,
            api_key=GOOD_KEY,
        )
        with pytest.raises(Exception, match="Unmapped prompt format") as caught:
            text_completion(
                model="claude-3-haiku-20240307", custom_llm_provider="anthropic",
                prompt=[1, 2], mock_response=MOCK_TEXT, api_base=server.url, api_key=GOOD_KEY,
            )
        assert server.calls == []
    assert caught.value.__class__ is Exception
    assert first_choice(view_of(answer_of(outcome)))["text"] == MOCK_TEXT


def test_prompts_mock_timeout() -> None:
    with pytest.raises(Timeout) as caught:
        text_completion(model=TEXT_MODEL, prompt="hi", mock_timeout=True, timeout=0)
    assert caught.value.status_code == TIMEOUT_STATUS


def test_prompts_mock_no_timeout() -> None:
    with pytest.raises(BadRequestError) as caught:
        text_completion(model=TEXT_MODEL, prompt="hi", mock_timeout=True)
    assert caught.value.status_code == BAD_REQUEST


def test_chat_one_user_message() -> None:
    views, call = requested("hello", CHAT_MODEL)
    assert call["path"] == CHAT_PATH
    assert call["body"]["messages"] == [{"role": "user", "content": "hello"}]
    assert "prompt" not in call["body"]
    assert views[0]["object"] == "text_completion"
    assert first_choice(views[0]).get("text") == CHAT_ANSWER
    assert views[0]["model"] == CHAT_MODEL


def test_chat_string_messages() -> None:
    views, call = requested(["first", "second"], CHAT_MODEL)
    messages: Final[JsonValue] = [
        {"role": "user", "content": "first"},
        {"role": "user", "content": "second"},
    ]
    assert call["body"]["messages"] == messages
    assert views[0]["object"] == "text_completion"


def test_chat_parameters_sent() -> None:
    with closing(TextServer()) as server:
        _ = text_completion(
            model=CHAT_MODEL,
            prompt="hello",
            max_tokens=5,
            stop=["x"],
            temperature=0.1,
            user="reader",
            api_base=server.url,
            api_key=GOOD_KEY,
        )
        body = server.calls[-1]["body"]
    assert body["max_tokens"] == MAX_TOKENS
    assert body["stop"] == ["x"]
    assert body["temperature"] == CHAT_TEMPERATURE
    assert body["user"] == "reader"


def test_chat_tokens_refused() -> None:
    with pytest.raises(Exception, match="Unmapped prompt format") as caught:
        text_completion(model=CHAT_MODEL, prompt=[1, 2])
    assert caught.value.__class__ is Exception


def test_chat_client_is_refused() -> None:
    with pytest.raises(UnsupportedCallArgument) as caught:
        text_completion(model=CHAT_MODEL, prompt="hi", client=object())
    assert caught.value.argument == "client"


def test_stream_text_chunks() -> None:
    views, call = requested("hi", stream=True)
    assert call["body"]["stream"] is True
    assert [first_choice(view).get("text") for view in views] == ["hi a", "hi b", "hi c", None]
    assert [first_choice(view).get("finish_reason") for view in views] == [
        None, None, None, FINISH_REASON,
    ]
    assert views[0]["object"] == "text_completion"


def test_stream_text_usage_last() -> None:
    views, call = requested("hi", stream=True, options={"include_usage": True})
    assert call["body"]["stream_options"] == {"include_usage": True}
    last = views[-1]["usage"]
    assert last is not None
    assert last["total_tokens"] == TOTAL_TOKENS
    assert last["prompt_tokens"] == PROMPT_TOKENS
    assert views[0]["usage"] is None


def test_stream_without_usage() -> None:
    views, _call = requested("hi", stream=True)
    usage = views[-1]["usage"]
    assert usage is not None
    assert usage["total_tokens"] == 0


def test_stream_async_text_chunks() -> None:
    views = asyncio.run(async_requested("hi"))
    assert [first_choice(view).get("text") for view in views] == ["hi a", "hi b", "hi c", None]


def test_stream_chat_chunks() -> None:
    views, call = requested("hello", CHAT_MODEL, stream=True)
    assert call["path"] == CHAT_PATH
    texts = [one_text(first_choice(view)["text"]) for view in views]
    assert [text for text in texts if text] == list(STREAM_PARTS)
    assert first_choice(views[-1])["finish_reason"] == FINISH_REASON


def test_stream_unknown_argument() -> None:
    with closing(TextServer()) as server, pytest.raises(UnsupportedCallArgument):
        _ = text_completion(
            model=TEXT_MODEL,
            prompt="hi",
            stream=True,
            shared_session=object(),
            api_base=server.url,
            api_key=GOOD_KEY,
        )
    assert server.calls == []


def test_text_provider_options() -> None:
    with closing(TextServer()) as server:
        text_completion(
            prompt="hi", model="fireworks_ai/llama-v3p1-8b-instruct", top_k=MAX_TOKENS,
            context_length_exceeded_behavior="truncate", safe_tokenization=False,
            metadata={"session_id": "abc"}, provider_affinity_header="x-session",
            api_base=server.url, api_key=GOOD_KEY,
        )
        (sent,) = server.calls
    assert header_of(sent, "x-session") == "abc"
    assert "metadata" not in sent["body"]
    assert sent["body"]["top_k"] == MAX_TOKENS
    assert sent["body"]["context_length_exceeded_behavior"] == "truncate"
    assert sent["body"]["safe_tokenization"] is False


def test_fireworks_text_reasoning() -> None:
    with closing(TextServer()) as server:
        text_completion(
            prompt="hi", model="fireworks_ai/accounts/fireworks/models/deepseek-v3p1",
            drop_params=False, chat_template_kwargs={"enable_thinking": False},
            reasoning_history="preserve", api_base=server.url, api_key=GOOD_KEY,
        )
        (sent,) = server.calls
    assert sent["body"]["reasoning_effort"] == "none"
    assert sent["body"]["reasoning_history"] == "preserve"
    assert "chat_template_kwargs" not in sent["body"]


@pytest.fixture(autouse=False)
def policy_server() -> Iterator[TextServer]:
    original = betterlite.drop_params
    try:
        betterlite.drop_params = False
        with closing(TextServer()) as server:
            yield server
    finally:
        betterlite.drop_params = original


TokenError = TypeVar("TokenError", UnsupportedParamsError, InternalServerError)


@contextmanager
def token_limit_error(
    server: TextServer, expected: type[TokenError], status: int,
) -> Iterator[None]:
    with pytest.raises(expected, match="max_completion_tokens") as raised:
        yield
    assert raised.value.status_code == status
    assert not server.calls


def test_text_unsupported(policy_server: TextServer) -> None:
    with token_limit_error(policy_server, UnsupportedParamsError, BAD_REQUEST):
        text_completion(
            prompt="hi", model=f"{TEXT_PROVIDER}/{TEXT_MODEL}", max_completion_tokens=2,
            drop_params=False, api_key=GOOD_KEY, api_base=policy_server.url,
        )


class ToolMock(TypedDict):
    tool_choice: str
    mock_response: str


class TextOptions(TypedDict, total=False):
    mock_response: str
    mock_tool_calls: JsonValue
    max_completion_tokens: int
    drop_params: bool
    stream: bool
    allowed_openai_params: list[str]


class InceptionCall(TypedDict):
    prompt: str
    model: str
    temperature: float
    drop_params: bool
    api_key: str
    api_base: str


@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_global_drop_setting(
    policy_server: TextServer, monkeypatch: pytest.MonkeyPatch, *, asynchronous: bool,
) -> None:
    monkeypatch.setenv("LITELLM_DROP_PARAMS", "true")
    betterlite.drop_params = env_settings().drop_params
    assert betterlite.drop_params
    options: InceptionCall = {
        "prompt": "hi",
        "model": "text-completion-inception/mercury-coder",
        "temperature": TEMPERATURE,
        "drop_params": False,
        "api_key": GOOD_KEY,
        "api_base": policy_server.url,
    }
    if asynchronous:
        asyncio.run(atext_completion(**options))
    else:
        text_completion(**options)
    (sent,) = policy_server.calls
    assert sent["path"] == "/v1/fim/completions"
    assert "temperature" not in sent["body"]


@pytest.mark.parametrize("field", ["allowed_openai_params", "additional_drop_params"])
@pytest.mark.parametrize(("count", "length"), [(256, 1), (1, 65_536)])
def test_text_parameter_limits(field: str, count: int, length: int) -> None:
    with closing(TextServer()) as server:
        names: list[str] = ["x" * length] * count
        args = {field: names}
        asyncio.run(atext_completion(
            prompt="hi", model=TEXT_MODEL, api_key=GOOD_KEY, api_base=server.url, **args,
        ))
        names.append("x")
        with pytest.raises(BadRequestError, match=field):
            asyncio.run(atext_completion(
                prompt="hi", model=TEXT_MODEL, api_key=GOOD_KEY, api_base=server.url, **args,
            ))
        assert [call["path"] for call in server.calls] == [TEXT_PATH]


@pytest.mark.parametrize(("model", "allowed"), [
    ("together_ai/model", []),
    (f"openai/{TEXT_MODEL}", ["max_completion_tokens"]),
])
def test_keyword_after_stream_drop(
    policy_server: TextServer, model: str, allowed: list[str],
) -> None:
    with token_limit_error(policy_server, InternalServerError, CONNECTION_STATUS):
        text_completion(
            model=model, prompt="hi", stream=True, max_completion_tokens=2,
            additional_drop_params=["stream"], allowed_openai_params=[*allowed],
            api_base=policy_server.url, api_key=GOOD_KEY,
        )


@pytest.mark.parametrize("provider", ["fireworks_ai", "text-completion-openai"])
@pytest.mark.parametrize("by_count", [True, False])
def test_text_scope_limits(policy_server: TextServer, provider: str, *, by_count: bool) -> None:
    name = "x-scope"
    capacity = 65_536 - 2 * (len(provider) + len(name)) - len("end")
    count, width = (255, 1) if by_count else (1, capacity)
    scopes: list[JsonValue] = [
        {"custom_llm_provider": provider, "extra_headers": {name: "x" * width}}
    ] * count
    scopes.append({"custom_llm_provider": provider, "extra_headers": {name: "end"}})
    text_completion(
        prompt="hi", model=TEXT_MODEL, api_base=policy_server.url, api_key=GOOD_KEY,
        provider_specific_header=scopes,
    )
    if by_count:
        scopes.append(scopes[-1])
    else:
        scopes[-1] = {"custom_llm_provider": provider, "extra_headers": {name: "ends"}}
    with pytest.raises(BadRequestError, match="provider_specific_header"):
        text_completion(
            prompt="hi", model=TEXT_MODEL, api_base=policy_server.url, api_key=GOOD_KEY,
            provider_specific_header=scopes,
        )
    (sent,) = policy_server.calls
    if provider == TEXT_PROVIDER:
        assert header_of(sent, name) == "end"
    else:
        assert name not in sent["headers"]


@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_stream_drop(policy_server: TextServer, *, asynchronous: bool) -> None:
    model = "together_ai/model"
    if asynchronous:
        result = asyncio.run(atext_completion(
            prompt="hi", model=model, stream=True, additional_drop_params=["stream"],
            api_base=policy_server.url, api_key=GOOD_KEY,
        ))
    else:
        result = text_completion(
            prompt="hi", model=model, stream=True, additional_drop_params=["stream"],
            api_base=policy_server.url, api_key=GOOD_KEY,
        )
    assert first_choice(view_of(answer_of(result)))["text"] == "done hi"
    (sent,) = policy_server.calls
    assert "stream" not in sent["body"]


class StreamCall(TypedDict, total=False):
    model: str | None
    engine: str
    max_completion_tokens: int
    allowed_openai_params: list[JsonValue]


StreamError: TypeAlias = InternalServerError | APIConnectionError | RateLimitError
# the sync wrapper names the rewritten model and its provider, the async one the model argument
STREAM_NAMES: Final[dict[bool, tuple[str, str | None]]] = {
    False: (f"{TEXT_PROVIDER}/{TEXT_MODEL}", "openai"),
    True: (OPENAI_TEXT, None),
}


def failing_events(message: str, *texts: str) -> list[dict[str, JsonValue]]:
    frames = [text_frame(0, text, None) for text in texts]
    return [*frames, {"error": {"message": message}}]


def opened_stream(
    server: TextServer, call: StreamCall, *, asynchronous: bool
) -> TextCompletionStreamWrapper:
    if asynchronous:
        outcome = asyncio.run(atext_completion(
            prompt="hi", stream=True, api_base=server.url, api_key=GOOD_KEY, **call,
        ))
    else:
        outcome = text_completion(
            prompt="hi", stream=True, api_base=server.url, api_key=GOOD_KEY, **call,
        )
    return STREAM.validate_python(outcome)


def next_chunk(
    stream: TextCompletionStreamWrapper, *, asynchronous: bool
) -> TextCompletionResponse:
    if asynchronous:
        return asyncio.run(anext(stream))
    return next(stream)


def assert_named(
    stream: TextCompletionStreamWrapper, error: StreamError, *, asynchronous: bool
) -> None:
    model, provider = STREAM_NAMES[asynchronous]
    assert (stream.model, stream.custom_llm_provider) == (model, provider)
    assert (error.model, error.llm_provider) == (model, "openai")


@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_before_error(*, asynchronous: bool) -> None:
    with closing(TextServer(failing_events("stream failed", "hello", " world"))) as server:
        stream = opened_stream(server, {"model": OPENAI_TEXT}, asynchronous=asynchronous)
        first = next_chunk(stream, asynchronous=asynchronous)
        second = next_chunk(stream, asynchronous=asynchronous)
        with pytest.raises(InternalServerError) as raised:
            next_chunk(stream, asynchronous=asynchronous)
        with pytest.raises(StopAsyncIteration if asynchronous else StopIteration):
            next_chunk(stream, asynchronous=asynchronous)
    texts = [first_choice(view_of(chunk))["text"] for chunk in (first, second)]
    assert texts == ["hello", " world"]
    assert raised.value.status_code == CONNECTION_STATUS
    assert_named(stream, raised.value, asynchronous=asynchronous)


@pytest.mark.parametrize(("message", "expected", "status"), [
    ("upstream returned 429", RateLimitError, RATE_LIMITED),
    ("stream failed", InternalServerError, CONNECTION_STATUS),
])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_error_status(
    message: str, expected: type[StreamError], status: int, *, asynchronous: bool,
) -> None:
    with closing(TextServer(failing_events(message))) as server:
        stream = opened_stream(server, {"model": OPENAI_TEXT}, asynchronous=asynchronous)
        with pytest.raises(expected) as raised:
            next_chunk(stream, asynchronous=asynchronous)
    assert raised.value.status_code == status
    assert_named(stream, raised.value, asynchronous=asynchronous)


# main.py#L7395 reads args[0] as the model, so LiteLLM names the prompt "hi" in both places
@pytest.mark.parametrize("positional", [False, True])
def test_async_text_outer_model(policy_server: TextServer, *, positional: bool) -> None:
    if positional:
        outcome = asyncio.run(atext_completion(
            "hi", TOGETHER_MODEL, stream=True, max_completion_tokens=2,
            api_base=policy_server.url, api_key=GOOD_KEY,
        ))
    else:
        outcome = asyncio.run(atext_completion(
            "hi", model=TOGETHER_MODEL, stream=True, max_completion_tokens=2,
            api_base=policy_server.url, api_key=GOOD_KEY,
        ))
    stream = STREAM.validate_python(outcome)
    with pytest.raises(APIConnectionError, match="max_completion_tokens") as raised:
        next_chunk(stream, asynchronous=True)
    assert (stream.model, stream.custom_llm_provider) == (TOGETHER_MODEL, None)
    assert (raised.value.model, raised.value.llm_provider) == (TOGETHER_MODEL, "openai")
    assert raised.value.status_code == CONNECTION_STATUS
    assert not policy_server.calls


def test_async_text_engine_error() -> None:
    with closing(TextServer(failing_events("stream failed"))) as server:
        call: StreamCall = {"model": None, "engine": TOGETHER_MODEL}
        stream = opened_stream(server, call, asynchronous=True)
        with pytest.raises(InternalServerError) as raised:
            next_chunk(stream, asynchronous=True)
        (sent,) = server.calls
    assert sent["body"]["model"] == "model"
    assert (stream.model, stream.custom_llm_provider) == (None, None)
    assert (raised.value.model, raised.value.llm_provider) == (None, "openai")
    assert raised.value.status_code == CONNECTION_STATUS
    with pytest.raises(KeyError, match="model"):
        asyncio.run(atext_completion(prompt="hi", engine=TOGETHER_MODEL, stream=True))


@pytest.mark.parametrize(("asynchronous", "expected"), [
    (False, InternalServerError),
    (True, APIConnectionError),
])
def test_text_keyword_failure(
    policy_server: TextServer, expected: type[StreamError], *, asynchronous: bool,
) -> None:
    call: StreamCall = {
        "model": OPENAI_TEXT,
        "max_completion_tokens": 2,
        "allowed_openai_params": ["max_completion_tokens"],
    }
    stream = opened_stream(policy_server, call, asynchronous=asynchronous)
    with pytest.raises(expected, match="max_completion_tokens") as raised:
        next_chunk(stream, asynchronous=asynchronous)
    assert raised.value.status_code == CONNECTION_STATUS
    assert_named(stream, raised.value, asynchronous=asynchronous)
    assert not policy_server.calls
