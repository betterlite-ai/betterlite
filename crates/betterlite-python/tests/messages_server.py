import importlib
import json
import threading
import time
from collections.abc import AsyncIterator, Awaitable, Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, Final, Protocol, Self, TypeAlias, TypedDict, runtime_checkable

from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

HOST: Final = "127.0.0.1"
STATUS_OK: Final = 200
STATUS_UNAUTHORIZED: Final = 401
GOOD_KEY: Final = "test-key"
BAD_KEY: Final = "bad-key"
MODEL: Final = "claude-sonnet-4-5"
PROVIDER: Final = "anthropic"
MESSAGES_PATH: Final = "/v1/messages"
API_KEY_HEADER: Final = "x-api-key"
ERROR_MESSAGE: Final = "invalid x-api-key"
MESSAGES: Final[list[JsonValue]] = [{"role": "user", "content": "Hi"}]
TOOLS: Final[list[JsonValue]] = [
    {
        "name": "lookup",
        "description": "Look something up",
        "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}},
    }
]
METADATA: Final[dict[str, JsonValue]] = {"user_id": "user-1"}
SYSTEM_BLOCKS: Final[list[JsonValue]] = [{"type": "text", "text": "be brief"}]
THINKING: Final[dict[str, JsonValue]] = {"type": "enabled", "budget_tokens": 1024}
TOOL_CHOICE: Final[dict[str, JsonValue]] = {"type": "auto"}
STOP_SEQUENCES: Final[list[JsonValue]] = ["END"]
RESPONSE: Final[dict[str, JsonValue]] = {
    "id": "msg_test",
    "type": "message",
    "role": "assistant",
    "model": MODEL,
    "content": [{"type": "text", "text": "Hello from the fake"}],
    "stop_reason": "end_turn",
    "stop_sequence": None,
    "usage": {"input_tokens": 3, "output_tokens": 4},
}
FRAMES: Final[list[str]] = [
    (
        "event: message_start\n"
        'data: {"type":"message_start","message":{"id":"msg_test","type":"message",'
        '"role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,'
        '"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}}\n\n'
    ),
    (
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,'
        '"content_block":{"type":"text","text":""}}\n\n'
    ),
    (
        "event: content_block_delta\n"
        'data: {"type":"content_block_delta","index":0,'
        '"delta":{"type":"text_delta","text":"Hi"}}\n\n'
    ),
    (
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
    ),
    (
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"end_turn",'
        '"stop_sequence":null},"usage":{"output_tokens":4}}\n\n'
    ),
    (
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    ),
]
STREAM_BYTES: Final = "".join(FRAMES).encode()

CallArgument: TypeAlias = JsonValue
Request: TypeAlias = dict[str, JsonValue]
REQUEST: Final[TypeAdapter[Request]] = TypeAdapter(dict[str, JsonValue])


class RecordedCall(TypedDict):
    path: str
    headers: dict[str, str]
    body: Request


class MessagesServer(ThreadingHTTPServer):
    daemon_threads = True
    calls: list[RecordedCall]
    answer_delay: float

    def __init__(self) -> None:
        super().__init__((HOST, 0), _Handler)
        self.calls = []
        self.answer_delay = 0.0
        _Handler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}"

    def record(self, path: str, headers: dict[str, str], body: Request) -> None:
        recorded: RecordedCall = {"path": path, "headers": headers, "body": body}
        self.calls.append(recorded)

    @override
    def __enter__(self) -> Self:
        return self

    @override
    def __exit__(
        self,
        _exc_type: type[BaseException] | None,
        _exc_value: BaseException | None,
        _traceback: TracebackType | None,
    ) -> None:
        self.shutdown()
        self.server_close()
        self.thread.join()


class _Handler(BaseHTTPRequestHandler):
    owner: ClassVar[MessagesServer]

    def do_POST(self) -> None:
        declared = self.headers.get("Content-Length")
        raw = b"{}" if declared is None else self.rfile.read(int(declared))
        body = REQUEST.validate_json(raw)
        self.owner.record(self.path, dict(self.headers.items()), body)
        if self.owner.answer_delay > 0.0:
            time.sleep(self.owner.answer_delay)
        if self.headers.get(API_KEY_HEADER) == BAD_KEY:
            self.reply_error()
            return
        if body.get("stream") is True:
            self.stream()
            return
        self.reply()

    def reply(self) -> None:
        encoded = json.dumps(RESPONSE).encode()
        self.send_response(STATUS_OK)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def reply_error(self) -> None:
        payload: dict[str, JsonValue] = {
            "type": "error",
            "error": {"type": "authentication_error", "message": ERROR_MESSAGE},
        }
        encoded = json.dumps(payload).encode()
        self.send_response(STATUS_UNAUTHORIZED)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def stream(self) -> None:
        self.send_response(STATUS_OK)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for frame in FRAMES:
            self.wfile.write(frame.encode())
            self.wfile.flush()


@runtime_checkable
class ByteStream(Protocol):
    def __iter__(self) -> Iterator[bytes]: ...


@runtime_checkable
class AsyncByteStream(Protocol):
    def __aiter__(self) -> AsyncIterator[bytes | str]: ...


Answer: TypeAlias = Request | ByteStream | AsyncByteStream | None


class ReferenceCall(Protocol):
    def __call__(self, *args: CallArgument, **kwargs: CallArgument) -> Answer: ...


class ReferenceAsyncCall(Protocol):
    def __call__(self, *args: CallArgument, **kwargs: CallArgument) -> Awaitable[Answer]: ...


class ReferenceSync(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall: ...


class ReferenceAsync(Protocol):
    def __getattr__(self, name: str) -> ReferenceAsyncCall: ...


class ReferenceErrors(Protocol):
    def __getattr__(self, name: str) -> type[BaseException]: ...


LITELLM_MESSAGES: ReferenceSync = importlib.import_module("litellm.messages")
LITELLM_ANTHROPIC: ReferenceSync = importlib.import_module("litellm.anthropic_interface.messages")
LITELLM_ASYNC: ReferenceAsync = importlib.import_module("litellm.anthropic_interface.messages")
LITELLM_ERRORS: ReferenceErrors = importlib.import_module("litellm.exceptions")


def reference_dict(result: Answer) -> dict[str, JsonValue]:
    match result:
        # dicts first: a runtime-checkable protocol matches any object with __iter__
        case dict():
            return REQUEST.validate_python(result)
        case object():
            raise AssertionError("the reference call answered no response object")


async def reference_stream_async(result: Awaitable[Answer]) -> AsyncByteStream:
    match await result:
        case AsyncByteStream() as stream:
            return stream
        case dict() | ByteStream() | None:
            raise AssertionError("the reference call answered no async iterator")


def recorded_header(server: MessagesServer, index: int, name: str) -> str | None:
    lowered = name.lower()
    for header, value in server.calls[index]["headers"].items():
        if header.lower() == lowered:
            return value
    return None
