import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, Final, Self

from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

HOST = "127.0.0.1"
OK = 200
BAD_REQUEST = 400
UNAUTHORIZED = 401
NOT_FOUND = 404
BROKEN = 500
GOOD_KEY = "sk-test"
BAD_KEY = "bad-key"
GOOD_MODEL = "gpt-4o"
CONTENT = "hello"
DELTAS: Final[tuple[str, ...]] = ("hello", " world")
RESPONSES_PATH = "/v1/responses"
CHAT_PATH = "/v1/chat/completions"
VECTOR_PREFIX = "/v1/vector_stores/"
SEARCH_SUFFIX = "/search"
CANCEL_SUFFIX = "/cancel"
COMPACT_SUFFIX = "/compact"
INPUT_ITEMS_SUFFIX = "/input_items"
RESPONSE_ID = "resp_1"
MESSAGE_ID = "msg_1"
CHAT_ID = "chatcmpl-1"
TOOL_CALL_ID = "call_1"
TOOL_NAME = "litellm_file_search"
FILE_ID = "file-1"
FILENAME = "notes.txt"
VECTOR_STORE_ID = "vs-1"
SEARCH_QUERY = "what is betterlite"
SEARCH_TEXT = "betterlite is a Rust rewrite"
CREATED_AT = 1741476542

USAGE: dict[str, JsonValue] = {
    "input_tokens": 2,
    "output_tokens": 1,
    "total_tokens": 3,
}
CHAT_USAGE: dict[str, JsonValue] = {
    "prompt_tokens": 2,
    "completion_tokens": 1,
    "total_tokens": 3,
}


class ResponsesRequest(TypedDict, total=False):
    model: str
    input: JsonValue
    stream: bool
    tools: list[JsonValue]
    include: list[str]


class ChatMessage(TypedDict, total=False):
    role: str
    content: str | None
    tool_calls: list[JsonValue]
    tool_call_id: str


class ChatRequest(TypedDict, total=False):
    model: str
    messages: list[ChatMessage]
    tools: list[JsonValue]
    stream: bool


class CallRecord(TypedDict):
    path: str
    headers: dict[str, str]
    body: dict[str, JsonValue]


BODY: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
RESPONSES_REQUEST: Final[TypeAdapter[ResponsesRequest]] = TypeAdapter(ResponsesRequest)
CHAT_REQUEST: Final[TypeAdapter[ChatRequest]] = TypeAdapter(ChatRequest)


def message_item() -> dict[str, JsonValue]:
    block: dict[str, JsonValue] = {"type": "output_text", "text": CONTENT, "annotations": []}
    return {
        "type": "message",
        "id": MESSAGE_ID,
        "status": "completed",
        "role": "assistant",
        "content": [block],
    }


def response_body(model: str, output: list[JsonValue]) -> dict[str, JsonValue]:
    return {
        "id": RESPONSE_ID,
        "object": "response",
        "created_at": CREATED_AT,
        "status": "completed",
        "model": model,
        "output": output,
        "usage": dict(USAGE),
    }


def chat_reply(model: str, message: dict[str, JsonValue], finish: str) -> dict[str, JsonValue]:
    choice: dict[str, JsonValue] = {}
    choice["index"] = 0
    choice["message"] = message
    choice["finish_reason"] = finish
    reply: dict[str, JsonValue] = {}
    reply["id"] = CHAT_ID
    reply["object"] = "chat.completion"
    reply["created"] = CREATED_AT
    reply["model"] = model
    reply["choices"] = [choice]
    reply["usage"] = CHAT_USAGE
    return reply


def tool_call_message(call_id: str) -> dict[str, JsonValue]:
    arguments: dict[str, JsonValue] = {"queries": [SEARCH_QUERY]}
    function: dict[str, JsonValue] = {
        "name": TOOL_NAME,
        "arguments": json.dumps(arguments),
    }
    call: dict[str, JsonValue] = {"id": call_id, "type": "function", "function": function}
    return {"role": "assistant", "content": None, "tool_calls": [call]}


def search_page() -> dict[str, JsonValue]:
    content: dict[str, JsonValue] = {"type": "text", "text": SEARCH_TEXT}
    result: dict[str, JsonValue] = {
        "file_id": FILE_ID,
        "filename": FILENAME,
        "score": 0.9,
        "attributes": {},
        "content": [content],
    }
    return {
        "object": "vector_store.search_results.page",
        "search_query": SEARCH_QUERY,
        "data": [result],
        "has_more": False,
    }


class ResponsesServer(ThreadingHTTPServer):
    daemon_threads = True
    calls: list[CallRecord]

    def __init__(self) -> None:
        super().__init__((HOST, 0), _Handler)
        self.calls = []
        self.tool_call_id = TOOL_CALL_ID
        self.delay = 0.0
        self.active = 0
        self.max_active = 0
        self.lock = threading.Lock()
        _Handler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    # one in-flight POST per handler thread, counted so a test can see two calls overlap
    def begin(self) -> None:
        with self.lock:
            self.active += 1
            self.max_active = max(self.max_active, self.active)
        if self.delay:
            time.sleep(self.delay)

    def end(self) -> None:
        with self.lock:
            self.active -= 1

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}/v1"

    def record(self, path: str, headers: dict[str, str], body: dict[str, JsonValue]) -> None:
        self.calls.append({"path": path, "headers": headers, "body": body})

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
    owner: ClassVar["ResponsesServer"]

    def do_GET(self) -> None:
        self.owner.record(self.path, dict(self.headers.items()), {})
        if not self.authorized():
            return
        if self.path.startswith(f"{RESPONSES_PATH}/"):
            self.reply(OK, response_body(GOOD_MODEL, [message_item()]))
            return
        self.send_error(NOT_FOUND)

    def do_DELETE(self) -> None:
        self.owner.record(self.path, dict(self.headers.items()), {})
        authorized = self.authorized()
        if not self.path.startswith(f"{RESPONSES_PATH}/"):
            self.send_error(NOT_FOUND)
            return
        if not authorized:
            return
        deleted: dict[str, JsonValue] = {"id": RESPONSE_ID, "object": "response", "deleted": True}
        self.reply(OK, deleted)

    def do_POST(self) -> None:
        declared = self.headers.get("Content-Length")
        raw = b"{}" if declared is None else self.rfile.read(int(declared))
        body = BODY.validate_json(raw)
        self.owner.record(self.path, dict(self.headers.items()), body)
        self.owner.begin()
        try:
            self.answer_post(body)
        finally:
            self.owner.end()

    def answer_post(self, body: dict[str, JsonValue]) -> None:
        if not self.authorized():
            return
        if self.path == RESPONSES_PATH:
            self.answer(body)
            return
        if self.path == CHAT_PATH:
            self.chat(body)
            return
        if self.path.startswith(VECTOR_PREFIX) and self.path.endswith(SEARCH_SUFFIX):
            self.reply(OK, search_page())
            return
        if self.lifecycle_path():
            self.reply(OK, {"id": RESPONSE_ID, "object": "response", "status": "completed"})
            return
        self.send_error(NOT_FOUND)

    def authorized(self) -> bool:
        if self.headers.get("Authorization") == f"Bearer {GOOD_KEY}":
            return True
        denied: dict[str, JsonValue] = {
            "message": "Incorrect API key provided: bad-key",
            "type": "invalid_request_error",
        }
        self.reply(UNAUTHORIZED, {"error": denied})
        return False

    def lifecycle_path(self) -> bool:
        return (
            self.path.endswith(CANCEL_SUFFIX)
            or self.path.endswith(COMPACT_SUFFIX)
            or self.path.endswith(INPUT_ITEMS_SUFFIX)
        )

    def answer(self, body: dict[str, JsonValue]) -> None:
        request = RESPONSES_REQUEST.validate_python(body)
        model = request.get("model")
        if model is None:
            missing: dict[str, JsonValue] = {
                "message": "model is required", "type": "invalid_request_error",
            }
            self.reply(BAD_REQUEST, {"error": missing})
            return
        if request.get("stream") is True:
            self.stream(model)
            return
        self.reply(OK, response_body(model, [message_item()]))

    def chat(self, body: dict[str, JsonValue]) -> None:
        request = CHAT_REQUEST.validate_python(body)
        model = request.get("model")
        if model is None:
            missing: dict[str, JsonValue] = {
                "message": "model is required", "type": "invalid_request_error",
            }
            self.reply(BAD_REQUEST, {"error": missing})
            return
        reply = chat_reply(model, {"role": "assistant", "content": CONTENT}, "stop")
        if not has_tool_result(request):
            reply = chat_reply(model, tool_call_message(self.owner.tool_call_id), "tool_calls")
        self.reply(OK, reply)

    def stream(self, model: str) -> None:
        self.send_response(OK)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.frame({"type": "response.created", "response": response_body(model, [])})
        for delta in DELTAS:
            self.frame(
                {
                    "type": "response.output_text.delta",
                    "item_id": MESSAGE_ID,
                    "output_index": 0,
                    "content_index": 0,
                    "delta": delta,
                }
            )
        self.frame(
            {"type": "response.completed", "response": response_body(model, [message_item()])}
        )
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def frame(self, event: dict[str, JsonValue]) -> None:
        self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        self.wfile.flush()

    def reply(self, status: int, payload: dict[str, JsonValue]) -> None:
        encoded = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


def header_of(call_record: CallRecord, name: str) -> str | None:
    lowered = name.lower()
    for header, value in call_record["headers"].items():
        if header.lower() == lowered:
            return value
    return None


def has_tool_result(request: ChatRequest) -> bool:
    messages = request.get("messages")
    if messages is None:
        return False
    return any(message.get("role") == "tool" for message in messages)
