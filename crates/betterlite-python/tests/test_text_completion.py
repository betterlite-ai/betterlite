import asyncio
import importlib
import inspect
import json
import threading
import traceback
from collections.abc import Iterator
from contextlib import closing, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import ClassVar, Final, Literal, Protocol, TypeVar, runtime_checkable

import pytest
from httpx2 import Headers
from pydantic import InstanceOf, JsonValue, TypeAdapter
from typing_extensions import TypedDict, Unpack

import betterlite
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._settings.env import env_settings
from betterlite._text import TextCompletionStreamWrapper
from betterlite.exceptions import (
    APIConnectionError,
    AuthenticationError,
    BadRequestError,
    ContextWindowExceededError,
    InternalServerError,
    RateLimitError,
    Timeout,
    UnsupportedParamsError,
)
from betterlite.main import atext_completion, text_completion
from betterlite.router import Router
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
TOGETHER_MODEL: Final = "together_ai/model"
OPENAI_TEXT: Final = f"openai/{TEXT_MODEL}"
TIMEOUT_STATUS: Final = 408
USAGE: Final[dict[str, JsonValue]] = {
    "prompt_tokens": PROMPT_TOKENS,
    "completion_tokens": COMPLETION_TOKENS,
    "total_tokens": TOTAL_TOKENS,
}
TEXT_FRAME: Final[dict[str, JsonValue]] = {
    "id": COMPLETION_ID, "object": "text_completion", "created": CREATED, "model": TEXT_MODEL,
}
USAGE_FRAME: Final[dict[str, JsonValue]] = {**TEXT_FRAME, "choices": [], "usage": USAGE}
CONTEXT_ERROR: Final = b'{"error":{"message":"exceed context limit"}}'
NESTED: Final = b"[" * 130 + b"0" + b"]" * 130
DEEP_ERROR: Final = b'{"session_token":"fixture-only","metadata":' + NESTED + b"}"
WIDE_ERROR: Final = '"retry Bearer fixture-only"'.encode("utf-16")
AUTH_BODY: Final[dict[str, JsonValue]] = {
    "error": {
        "message": AUTH_TEXT, "type": "invalid_request_error",
        "param": None, "code": "invalid_api_key", "session_token": "fixture-only",
    }
}

PROVIDER_ERROR: Final[dict[str, JsonValue]] = {
    "message": "provider failed", "type": "vendor", "param": "prompt", "code": "busy",
    "metadata": {"attempts": [1, 2], "reset": None},
}
PROVIDER_BODY: Final[dict[str, JsonValue]] = {"error": PROVIDER_ERROR}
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

def prompt_texts(value: JsonValue) -> list[str]:
    match value:
        case str():
            return [value]
        case [int(), *_] | [[int(), *_], *_]:
            return [TOKENS_TEXT]
        case list():
            return [one_text(item) for item in value]
        case bool() | int() | float() | None | dict():
            return []

def text_frame(index: int, text: str, finish_reason: str | None) -> dict[str, JsonValue]:
    choice: dict[str, JsonValue] = {
        "index": index, "text": text, "finish_reason": finish_reason, "logprobs": None,
    }
    return {**TEXT_FRAME, "choices": [choice]}

def chat_frame(content: str | None, finish_reason: str | None) -> dict[str, JsonValue]:
    delta: dict[str, JsonValue] = {} if content is None else {"content": content}
    choice: dict[str, JsonValue] = {
        "index": 0, "delta": delta, "finish_reason": finish_reason,
    }
    return {
        "id": CHAT_ID, "object": "chat.completion.chunk", "created": CREATED, "model": CHAT_MODEL,
        "choices": [choice],
    }

class TextServer(ThreadingHTTPServer):
    daemon_threads = True
    calls: list[RecordedCall]

    def __init__(self, failure: str | None = None, *texts: str) -> None:
        super().__init__((HOST, 0), TextHandler)
        self.calls = []
        self.status = OK
        self.content = json.dumps(PROVIDER_BODY).encode()
        self.mime = JSON_TYPE
        self.resume = threading.Event()
        self.resume.set()
        self.failure = failure
        self.texts = texts
        TextHandler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}{API_BASE_PATH}"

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
        headers = dict(self.headers.items())
        self.owner.calls.append({"path": self.path, "headers": headers, "body": body})
        if self.headers.get("Authorization") != f"Bearer {GOOD_KEY}":
            self.reply(UNAUTHORIZED, json.dumps(AUTH_BODY).encode())
            return
        if self.owner.status != OK:
            self.reply(self.owner.status, self.owner.content)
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
        response: dict[str, JsonValue] = {**USAGE_FRAME, "choices": choices}
        self.reply(OK, json.dumps(response).encode())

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
        self.reply(OK, json.dumps(payload).encode())

    def text_stream(self, prompts: list[str]) -> None:
        self.start_stream()
        failure = self.owner.failure
        if failure is not None:
            for text in self.owner.texts:
                self.frame(text_frame(0, text, None))
                if not self.owner.resume.wait(5):
                    return
            self.frame({"error": {"message": failure}})
            return
        for index, prompt in enumerate(prompts):
            for part in STREAM_PARTS:
                self.frame(text_frame(index, f"{prompt} {part}", None))
            self.frame(text_frame(index, "", FINISH_REASON))
        self.frame(USAGE_FRAME)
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

    def reply(self, status: int, encoded: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", self.owner.mime)
        self.send_header("Set-Cookie", "session=fixture-only")
        self.send_header("Retry-After", "7")
        self.send_header("X-Request-ID", "req-42")
        self.send_header("WWW-Authenticate", 'Basic realm="one,two"')
        self.send_header("WWW-Authenticate", "Bearer")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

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
    choices = view["choices"]
    assert choices
    return choices[0]

async def async_texts_of(stream: TextCompletionStreamWrapper) -> list[ResponseView]:
    chunks = [chunk.model_dump() async for chunk in stream]
    return [VIEW.validate_python(chunk) for chunk in chunks]

# one server and one recorded call per request: the answer arrives as the kind the call asked for
def requested(
    prompt: JsonValue, model: str = TEXT_MODEL, provider: str | None = None,
    *, stream: bool | None = None, options: dict[str, JsonValue] | None = None,
) -> tuple[list[ResponseView], RecordedCall]:
    with closing(TextServer()) as server:
        outcome = text_completion(
            model=model, prompt=prompt, custom_llm_provider=provider, stream=stream,
            stream_options=options, api_base=server.url, api_key=GOOD_KEY,
        )
        if stream is True:
            views = chunk_views(STREAM.validate_python(outcome))
            return views, server.calls[-1]
        return [view_of(answer_of(outcome))], server.calls[-1]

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
    assert Headers(call["headers"]).get("authorization") == f"Bearer {GOOD_KEY}"
    assert views[0]["object"] == "text_completion"
    assert [len(view["choices"]) for view in views] == [count]

def test_prompts_join_indexes() -> None:
    views, _call = requested(["first", "second"])
    choices = views[0]["choices"]
    assert [choice.get("index") for choice in choices] == [0, 1]
    assert [choice.get("text") for choice in choices] == ["done first", "done second"]

def test_prompts_parameters_reach() -> None:
    expected: dict[str, JsonValue] = {
        "best_of": BEST_OF, "echo": True, "logit_bias": {"50256": -100}, "logprobs": 1,
        "max_tokens": MAX_TOKENS, "n": 1, "stop": ["\n"], "suffix": "end",
        "temperature": TEMPERATURE, "top_p": TOP_P, "user": "reader",
    }
    with closing(TextServer()) as server:
        outcome = text_completion(
            model=TEXT_MODEL, prompt="hi", best_of=2, echo=True, logit_bias={"50256": -100},
            logprobs=1, max_tokens=5, n=1, stop=["\n"], suffix="end", temperature=0.2, top_p=0.9,
            user="reader", api_base=server.url, api_key=GOOD_KEY,
        )
        assert expected.items() <= server.calls[-1]["body"].items()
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
    with closing(TextServer()) as server, pytest.raises(AuthenticationError) as caught:
        text_completion(model=TEXT_MODEL, prompt="hi", api_base=server.url, api_key=BAD_KEY)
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
            model=CHAT_MODEL, prompt="hello", max_tokens=5, stop=["x"], temperature=0.1,
            user="reader", api_base=server.url, api_key=GOOD_KEY,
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
    with closing(TextServer()) as server:
        stream = opened_stream(server, TEXT_MODEL, asynchronous=True)
        views = asyncio.run(async_texts_of(stream))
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
            model=TEXT_MODEL, prompt="hi", stream=True, shared_session=object(),
            api_base=server.url, api_key=GOOD_KEY,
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
    assert Headers(sent["headers"]).get("x-session") == "abc"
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
        "prompt": "hi", "model": "text-completion-inception/mercury-coder",
        "temperature": TEMPERATURE, "drop_params": False,
        "api_key": GOOD_KEY, "api_base": policy_server.url,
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
        assert Headers(sent["headers"]).get(name) == "end"
    else:
        assert name not in sent["headers"]

RawKind = Literal[
    "additional_drop_params", "allowed_openai_params", "fireworks_ai", "text-completion-openai",
]

class RawCall(TypedDict, total=False):
    additional_drop_params: list[JsonValue]
    allowed_openai_params: list[JsonValue]
    provider_specific_header: list[JsonValue]
    timeout: str
    api_base: str

def raw_options(kind: RawKind, *, by_count: bool, over: bool) -> RawCall:
    extra = 1 if over else 0
    names: list[JsonValue] = ["x"] * (256 + extra) if by_count else ["x" * (65_536 + extra)]
    match kind:
        case "additional_drop_params":
            return {"additional_drop_params": names}
        case "allowed_openai_params":
            return {"allowed_openai_params": names}
        case "fireworks_ai" | "text-completion-openai":
            # the provider, header names and values are charged for every scope, unmatched too
            capacity = 65_536 - 2 * (len(kind) + len("x-scope")) - len("end")
            count, width = (255 + extra, 1) if by_count else (1, capacity)
            wide = "x" * width
            scope: JsonValue = {"custom_llm_provider": kind, "extra_headers": {"x-scope": wide}}
            last = "ends" if over and not by_count else "end"
            end: JsonValue = {"custom_llm_provider": kind, "extra_headers": {"x-scope": last}}
            return {"provider_specific_header": [*[scope] * count, end]}

def raw_text_call(options: RawCall, *, asynchronous: bool) -> None:
    if asynchronous:
        asyncio.run(atext_completion(prompt="hi", model=TEXT_MODEL, api_key=GOOD_KEY, **options))
    else:
        text_completion(prompt="hi", model=TEXT_MODEL, api_key=GOOD_KEY, **options)

@pytest.mark.parametrize(
    "kind", ["additional_drop_params", "allowed_openai_params", "fireworks_ai", TEXT_PROVIDER],
)
@pytest.mark.parametrize("by_count", [True, False])
@pytest.mark.parametrize("over", [False, True])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_raw_text_collections(
    policy_server: TextServer, kind: RawKind, *, by_count: bool, over: bool, asynchronous: bool,
) -> None:
    options = raw_options(kind, by_count=by_count, over=over)
    options["api_base"] = policy_server.url
    field = kind if kind.endswith("_params") else "provider_specific_header"
    if over:
        # a later timeout TextCallWire refuses proves the limit is read before the wire decode
        options["timeout"] = "soon"
        with pytest.raises(BadRequestError, match=field) as raised:
            raw_text_call(options, asynchronous=asynchronous)
        assert raised.value.status_code == BAD_REQUEST
    else:
        raw_text_call(options, asynchronous=asynchronous)
    scoped = [Headers(call["headers"]).get("x-scope") for call in policy_server.calls]
    assert scoped == ([] if over else ["end" if kind == TEXT_PROVIDER else None])

class StreamOptions(TypedDict, total=False):
    engine: str
    max_completion_tokens: int
    allowed_openai_params: list[JsonValue]
    additional_drop_params: list[JsonValue]

class StreamCall(StreamOptions, total=False):
    model: str | None
    api_base: str
    api_key: str

def direct_call(
    call: StreamCall, *, asynchronous: bool
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    if asynchronous:
        return asyncio.run(atext_completion(prompt="hi", stream=True, **call))
    return text_completion(prompt="hi", stream=True, **call)

@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_stream_drop(policy_server: TextServer, *, asynchronous: bool) -> None:
    call: StreamCall = {
        "model": TOGETHER_MODEL, "api_base": policy_server.url, "api_key": GOOD_KEY,
        "additional_drop_params": ["stream"],
    }
    result = direct_call(call, asynchronous=asynchronous)
    assert first_choice(view_of(answer_of(result)))["text"] == "done hi"
    (sent,) = policy_server.calls
    assert "stream" not in sent["body"]

NAMES: Final[dict[bool, tuple[str | None, str | None]]] = {
    False: (f"{TEXT_PROVIDER}/{TEXT_MODEL}", "openai"), True: (OPENAI_TEXT, None),
}

def opened_stream(
    server: TextServer, model: str | None, *, asynchronous: bool, routed: bool = False,
    api_key: str = GOOD_KEY, **options: Unpack[StreamOptions],
) -> TextCompletionStreamWrapper:
    if routed:
        params: dict[str, JsonValue] = {"model": model, "api_base": server.url, "api_key": api_key}
        entry: dict[str, JsonValue] = {"model_name": "text", "litellm_params": params}
        router = Router(model_list=[entry], num_retries=0)
        return STREAM.validate_python(router.text_completion("text", "hi", stream=True, **options))
    call: StreamCall = {**options, "model": model, "api_base": server.url, "api_key": api_key}
    return STREAM.validate_python(direct_call(call, asynchronous=asynchronous))

def next_chunk(
    stream: TextCompletionStreamWrapper, *, asynchronous: bool
) -> TextCompletionResponse:
    if asynchronous:
        return asyncio.run(stream.__anext__())
    return next(stream)

def assert_failure(
    stream: TextCompletionStreamWrapper, expected: type[Exception], status: int,
    names: tuple[str | None, str | None] | None = None, *, asynchronous: bool,
) -> None:
    with pytest.raises(expected) as raised:
        next_chunk(stream, asynchronous=asynchronous)
    model, provider = NAMES[asynchronous] if names is None else names
    assert (stream.model, stream.custom_llm_provider) == (model, provider)
    seen = raised.value
    match seen:
        case (
            InternalServerError() | APIConnectionError() | RateLimitError() | Timeout()
            | BadRequestError()
        ):
            assert (seen.model, seen.llm_provider, seen.status_code) == (model, "openai", status)
        case Exception():
            raise AssertionError(seen)

@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_before_error(*, asynchronous: bool) -> None:
    with closing(TextServer("stream failed", "hello", " world")) as server:
        server.resume.clear()
        stream = opened_stream(server, OPENAI_TEXT, asynchronous=asynchronous)
        assert not server.calls
        first = next_chunk(stream, asynchronous=asynchronous)
        assert first.choices[0].text == "hello"
        server.resume.set()
        second = next_chunk(stream, asynchronous=asynchronous)
        assert second.choices[0].text == " world"
        assert_failure(stream, InternalServerError, CONNECTION_STATUS, asynchronous=asynchronous)
    with pytest.raises(StopAsyncIteration if asynchronous else StopIteration):
        next_chunk(stream, asynchronous=asynchronous)

@pytest.mark.parametrize(("message", "expected", "status"), [
    ("upstream returned 429", RateLimitError, 429),
    ("stream failed", InternalServerError, CONNECTION_STATUS),
])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_error_status(
    message: str, expected: type[Exception], status: int, *, asynchronous: bool,
) -> None:
    with closing(TextServer(message)) as server:
        stream = opened_stream(server, OPENAI_TEXT, asynchronous=asynchronous)
        assert_failure(stream, expected, status, asynchronous=asynchronous)

# LiteLLM takes the first positional argument as the model, so it reports the prompt there
@pytest.mark.parametrize("positional", [False, True])
def test_async_text_outer_model(policy_server: TextServer, *, positional: bool) -> None:
    args: tuple[JsonValue, ...] = ("hi", TOGETHER_MODEL) if positional else ("hi",)
    call: StreamCall = {} if positional else {"model": TOGETHER_MODEL}
    outcome = asyncio.run(atext_completion(
        *args, stream=True, max_completion_tokens=2, api_base=policy_server.url,
        api_key=GOOD_KEY, **call,
    ))
    stream = STREAM.validate_python(outcome)
    names = (TOGETHER_MODEL, None)
    assert_failure(stream, APIConnectionError, CONNECTION_STATUS, names, asynchronous=True)
    assert not policy_server.calls

@pytest.mark.parametrize(("message", "expected", "status"), [
    ("stream failed", InternalServerError, CONNECTION_STATUS),
    ("Request timed out.", Timeout, TIMEOUT_STATUS),
    ("invalid_request_error", BadRequestError, BAD_REQUEST),
])
def test_async_text_engine_error(message: str, expected: type[Exception], status: int) -> None:
    with closing(TextServer(message)) as server:
        stream = opened_stream(server, None, engine=TOGETHER_MODEL, asynchronous=True)
        assert_failure(stream, expected, status, (None, None), asynchronous=True)
        (sent,) = server.calls
    assert sent["body"]["model"] == "model"
    with pytest.raises(KeyError, match="model"):
        asyncio.run(atext_completion(prompt="hi", engine=TOGETHER_MODEL, stream=True))

@runtime_checkable
class ProviderHeaders(Protocol):
    litellm_response_headers: Headers

@pytest.mark.parametrize(("asynchronous", "requested", "routed"), [
    (False, OPENAI_TEXT, False), (False, OPENAI_TEXT, True), (True, OPENAI_TEXT, False),
    (True, None, False),
])
def test_text_open_headers(
    policy_server: TextServer, requested: str | None, *, asynchronous: bool, routed: bool,
) -> None:
    options: StreamOptions = {"engine": TOGETHER_MODEL} if requested is None else {}
    stream = opened_stream(
        policy_server, requested, asynchronous=asynchronous, routed=routed,
        api_key=BAD_KEY, **options,
    )
    model, provider = (requested, None) if asynchronous else NAMES[False]
    assert (stream.model, stream.custom_llm_provider) == (model, provider)
    with pytest.raises(AuthenticationError) as raised:
        next_chunk(stream, asynchronous=asynchronous)
    error = raised.value
    assert (error.model, error.llm_provider, error.status_code) == (model, "openai", UNAUTHORIZED)
    match error:
        case ProviderHeaders() as failure:
            headers = failure.litellm_response_headers
            assert headers["Set-Cookie"] == "session=fixture-only"
            assert headers["Retry-After"] == "7"
            assert headers["X-Request-ID"] == "req-42"
            assert headers.get_list("WWW-Authenticate") == ['Basic realm="one,two"', "Bearer"]
            assert headers["www-authenticate"] == 'Basic realm="one,two", Bearer'
        case AuthenticationError():
            pytest.fail("missing provider headers")
    assert "fixture-only" not in "".join(traceback.format_exception(error))
    if not routed:
        assert error.__cause__ is not None
        assert "provider_headers" not in str(error.__cause__)
    response = error.response
    assert response is not None
    if requested is None:
        assert policy_server.calls[0]["body"]["model"] == "model"
    if asynchronous:
        assert response.headers["content-type"] == JSON_TYPE
        assert response.headers["retry-after"] == "7"
        assert error.request_id == "req-42"
    else:
        assert "retry-after" not in response.headers
        assert "x-request-id" not in response.headers
        assert error.request_id is None

@pytest.mark.parametrize(("status", "expected", "kind", "code"), [
    (429, RateLimitError, "throttling_error", "429"),
    (500, InternalServerError, "internal_server_error", "busy"),
])
def test_async_text_open_body(
    policy_server: TextServer, status: int, expected: type[RateLimitError | InternalServerError],
    kind: str, code: str,
) -> None:
    policy_server.status = status
    expected_body = PROVIDER_ERROR.copy()
    if status == CONNECTION_STATUS:
        expected_body["message"] = "x" * 600_000
        upstream: dict[str, JsonValue] = {**expected_body, "access_token": "fixture-only"}
        response: dict[str, JsonValue] = {"error": upstream}
        policy_server.content = json.dumps(response).encode()
        expected_body = {**expected_body, "access_token": "REDACTED"}
    stream = opened_stream(policy_server, OPENAI_TEXT, asynchronous=True)
    with pytest.raises(expected) as raised:
        next_chunk(stream, asynchronous=True)
    error = raised.value
    assert error.status_code == status
    assert (error.type, error.param, error.code) == (kind, "prompt", code)
    assert error.body == expected_body
    assert error.response is not None
    content = b"" if status == CONNECTION_STATUS else json.dumps(PROVIDER_BODY).encode()
    assert error.response.content == content

@pytest.mark.parametrize(("status", "expected", "body", "mime"), [
    (BAD_REQUEST, ContextWindowExceededError, CONTEXT_ERROR, JSON_TYPE),
    (429, RateLimitError, b"price: \xa3", "text/plain; charset=iso-8859-1"),
    (429, RateLimitError, b"price: \xa3 Bearer fixture-only", "text/plain; charset=iso-8859-1"),
    (429, RateLimitError, DEEP_ERROR, JSON_TYPE),
    (429, RateLimitError, WIDE_ERROR, "application/json; charset=utf-16"),
])
def test_async_text_response(
    policy_server: TextServer,
    status: int,
    expected: type[ContextWindowExceededError | RateLimitError],
    body: bytes,
    mime: str,
) -> None:
    policy_server.status, policy_server.content, policy_server.mime = status, body, mime
    stream = opened_stream(policy_server, OPENAI_TEXT, asynchronous=True)
    with pytest.raises(expected) as raised:
        next_chunk(stream, asynchronous=True)
    error = raised.value
    assert error.response is not None
    assert error.__cause__ is not None
    assert "fixture-only" not in "".join(traceback.format_exception(error))
    assert error.response.headers["X-Request-ID"] == error.request_id == "req-42"
    if status == BAD_REQUEST:
        assert error.response.content == body
    else:
        assert error.body == ("retry REDACTED" if body == WIDE_ERROR else None)
        assert error.response.text == ('"retry REDACTED"' if body == WIDE_ERROR else "")


def test_router_text_before_error() -> None:
    with closing(TextServer("stream failed", "hello")) as server:
        stream = opened_stream(server, TOGETHER_MODEL, asynchronous=False, routed=True)
        assert (stream.model, stream.custom_llm_provider) == (TOGETHER_MODEL, "together_ai")
        assert next(stream).choices[0].text == "hello"
        with pytest.raises(InternalServerError) as raised:
            next(stream)
        assert (raised.value.model, raised.value.llm_provider) == (TOGETHER_MODEL, "together_ai")
        assert raised.value.status_code == CONNECTION_STATUS
        assert next(stream, None) is None
        assert server.calls[0]["body"]["model"] == "model"

@pytest.mark.parametrize(("asynchronous", "routed", "expected"), [
    (False, False, InternalServerError), (False, True, InternalServerError),
    (True, False, APIConnectionError),
])
def test_text_keyword_failure(
    policy_server: TextServer, expected: type[Exception], *, asynchronous: bool, routed: bool,
) -> None:
    stream = opened_stream(
        policy_server, OPENAI_TEXT, asynchronous=asynchronous, routed=routed,
        max_completion_tokens=2, allowed_openai_params=["max_completion_tokens"],
    )
    assert_failure(stream, expected, CONNECTION_STATUS, asynchronous=asynchronous)
    assert not policy_server.calls

@pytest.mark.parametrize("asynchronous", [False, True])
def test_text_unread(policy_server: TextServer, *, asynchronous: bool) -> None:
    stream = opened_stream(policy_server, OPENAI_TEXT, asynchronous=asynchronous)
    asyncio.run(stream.aclose())
    with pytest.raises(StopAsyncIteration if asynchronous else StopIteration):
        next_chunk(stream, asynchronous=asynchronous)
    assert not policy_server.calls
