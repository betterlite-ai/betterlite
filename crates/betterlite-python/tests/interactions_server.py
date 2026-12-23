import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from types import TracebackType
from typing import Final

from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

PATH: Final = "/v1beta/interactions"
BODY: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
EVENTS: Final = (
    {"event_type": "interaction.created", "interaction": {"id": "i1"}},
    {"event_type": "step.delta", "index": 0, "delta": {"text": "Hi"}},
    {"event_type": "interaction.completed", "interaction": {"status": "completed"}},
)


class Server(ThreadingHTTPServer):
    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), Handler)
        self.calls: list[tuple[str, str, dict[str, JsonValue], str | None]] = []
        self.url = f"http://127.0.0.1:{self.server_port}"
        self.thread = Thread(target=self.serve_forever)
        self.thread.start()

    @override
    def __exit__(
        self, _kind: type[BaseException] | None, _value: BaseException | None,
        _traceback: TracebackType | None,
    ) -> None:
        self.shutdown()
        self.server_close()
        self.thread.join()


class Handler(BaseHTTPRequestHandler):
    server: Server

    def do_POST(self) -> None:
        size = self.headers.get("Content-Length")
        raw = self.rfile.read(int(size)) if size else b""
        body = BODY.validate_json(raw) if raw else {}
        self.server.calls.append((self.command, self.path, body, self.headers.get("x-test")))
        if self.headers.get("x-goog-api-key") == "bad-key":
            self.reply(400, {"error": {"code": 400, "status": "INVALID_ARGUMENT",
                                      "message": "Invalid JSON payload received."}})
        elif body.get("stream") is True:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for event in EVENTS:
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        elif self.path.endswith(":cancel"):
            self.reply(200, {"id": "i1", "status": "cancelled"})
        else:
            self.reply(200, {"id": "i1", "status": "completed", "steps": [{"text": "Hi"}],
                             "outputs": [], "usage": {"total_tokens": 2}})

    do_GET = do_POST
    do_DELETE = do_POST

    def reply(self, status: int, data: dict[str, JsonValue]) -> None:
        content = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)
