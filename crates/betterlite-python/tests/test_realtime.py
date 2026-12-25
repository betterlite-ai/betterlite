import asyncio
import importlib
import inspect
import json
import threading
from collections.abc import Coroutine, Mapping
from contextlib import closing
from datetime import datetime
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import ClassVar, Final, Protocol, TypeAlias, runtime_checkable

import litellm
import pytest
from batch_server import parameter_rows
from litellm.integrations.custom_logger import CustomLogger as ReferenceLogger
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override
from websockets.asyncio.server import Server, ServerConnection, serve
from websockets.http11 import Request, Response

import betterlite
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._endpoints.payload import CallValue
from betterlite._native import NativeRealtimeError
from betterlite.integrations.custom_logger import CustomLogger
from betterlite.realtime_api import (
    BaseLLMException,
    MaskedHTTPStatusError,
    _arealtime,
    acreate_realtime_client_secret,
    acreate_realtime_transcription_session,
    arealtime_calls,
)
from betterlite.realtime_api.main import RealtimeWebSocket

HOST: Final = "127.0.0.1"
OK: Final = 200
UNAUTHORIZED: Final = 401
NOT_FOUND: Final = 404
GOOD_KEY: Final = "sk-test"
BAD_KEY: Final = "bad-key"
EPHEMERAL_KEY: Final = "ek-test"
MODEL: Final = "openai/gpt-4o-realtime-preview"
NO_CONFIG_MODEL: Final = "anthropic/claude-3-5-sonnet-latest"
RESOLVED_MODEL: Final = "gpt-4o-realtime-preview"
TRANSCRIPTION_MODEL: Final = "openai/gpt-realtime-whisper"
NESTED_MODEL: Final = "gpt-realtime-whisper"
INSTRUCTIONS: Final = "be brief"
CLIENTS_PATH: Final = "/v1/realtime/client_secrets"
TRANSCRIPTION_PATH: Final = "/v1/realtime/transcription_sessions"
CALLS_PATH: Final = "/v1/realtime/calls"
EXPIRES_AT: Final = 1710000000
SECONDS: Final = 60
SESSION_ID: Final = "sess-1"
EPHEMERAL_VALUE: Final = "ek-client-secret"
TRANSCRIPTION_VALUE: Final = "ek-transcription-secret"
AUTH_TEXT: Final = '{"error":{"message":"Incorrect API key provided: bad-key"}}'
SDP_OFFER: Final = b"v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\n"
SDP_ANSWER: Final = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n"
CLIENT_SECRET_BODY: Final[dict[str, JsonValue]] = {
    "value": EPHEMERAL_VALUE,
    "expires_at": EXPIRES_AT,
    "session": {"id": SESSION_ID, "type": "realtime", "model": RESOLVED_MODEL},
}
TRANSCRIPTION_BODY: Final[dict[str, JsonValue]] = {
    "client_secret": {"value": TRANSCRIPTION_VALUE, "expires_at": EXPIRES_AT},
}
CLIENT_SECRET_REQUEST: Final[dict[str, JsonValue]] = {
    "expires_after": {"anchor": "created_at", "seconds": SECONDS},
    "session": {"type": "realtime", "instructions": INSTRUCTIONS},
}
TRANSCRIPTION_REQUEST: Final[dict[str, JsonValue]] = {
    "input_audio_transcription": {"model": NESTED_MODEL},
}
GLOBALS_REQUEST: Final[dict[str, JsonValue]] = {"session": {"type": "realtime"}}
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
DUMP: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


class RecordedCall(TypedDict):
    path: str
    headers: dict[str, str]
    body: bytes


class NativeFailure(TypedDict):
    type: str
    message: str
    status_code: int


class ErrorCase(TypedDict):
    model: str
    reference: type[BaseException]
    ours: type[BaseException]
    name: str


FAILURE: Final[TypeAdapter[NativeFailure]] = TypeAdapter(NativeFailure)


class ReferenceAnswer(Protocol):
    def json(self) -> JsonValue: ...

    @property
    def text(self) -> str: ...


class ReferenceCall(Protocol):
    def __call__(self, **kwargs: CallValue) -> Coroutine[None, None, ReferenceAnswer]: ...


class ReferenceModule(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall: ...


class ErrorModule(Protocol):
    def __getattr__(self, name: str) -> type[BaseException]: ...


@runtime_checkable
class ErrorFields(Protocol):
    status_code: int
    message: str


OURS: ReferenceModule = importlib.import_module("betterlite.realtime_api")
REFERENCE_SECRET: ReferenceModule = importlib.import_module("litellm")
REFERENCE_TRANSCRIPTION: ReferenceModule = importlib.import_module("litellm")
REFERENCE_CALLS: ReferenceModule = importlib.import_module("litellm")
REFERENCE_ERRORS: ErrorModule = importlib.import_module(
    "litellm.llms.base_llm.chat.transformation"
)
REFERENCE_HTTP: ErrorModule = importlib.import_module(
    "litellm.llms.custom_httpx.http_handler"
)
ERROR_CASES: Final[tuple[ErrorCase, ...]] = (
    {
        "model": MODEL,
        "reference": REFERENCE_ERRORS.BaseLLMException,
        "ours": BaseLLMException,
        "name": "BaseLLMException",
    },
    {
        "model": NO_CONFIG_MODEL,
        "reference": REFERENCE_HTTP.MaskedHTTPStatusError,
        "ours": MaskedHTTPStatusError,
        "name": "MaskedHTTPStatusError",
    },
)


class RealtimeServer(ThreadingHTTPServer):
    daemon_threads = True
    calls: list[RecordedCall]
    thread: threading.Thread

    def __init__(self) -> None:
        super().__init__((HOST, 0), RealtimeHandler)
        self.calls = []
        RealtimeHandler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}"

    def close(self) -> None:
        self.shutdown()
        self.server_close()
        self.thread.join()


class RealtimeHandler(BaseHTTPRequestHandler):
    owner: ClassVar[RealtimeServer]

    def do_POST(self) -> None:
        declared = self.headers.get("Content-Length")
        body = b"" if declared is None else self.rfile.read(int(declared))
        self.owner.calls.append(
            {"path": self.path, "headers": dict(self.headers.items()), "body": body}
        )
        expected = EPHEMERAL_KEY if self.path == CALLS_PATH else GOOD_KEY
        if self.headers.get("Authorization") != f"Bearer {expected}":
            self.send_payload(UNAUTHORIZED, AUTH_TEXT, "application/json")
            return
        if self.path == CLIENTS_PATH:
            self.send_payload(OK, json.dumps(CLIENT_SECRET_BODY), "application/json")
        elif self.path == TRANSCRIPTION_PATH:
            self.send_payload(OK, json.dumps(TRANSCRIPTION_BODY), "application/json")
        elif self.path == CALLS_PATH:
            self.send_payload(OK, SDP_ANSWER, "application/sdp")
        else:
            self.send_payload(NOT_FOUND, "", "text/plain")

    def send_payload(self, status: int, text: str, kind: str) -> None:
        encoded = text.encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


def posted_fields(call: RecordedCall) -> dict[str, bytes]:
    kind = ""
    for name, value in call["headers"].items():
        if name.lower() == "content-type":
            kind = value
    boundary = kind.partition("boundary=")[2].split(";")[0].strip().strip('"').encode("ascii")
    fields: dict[str, bytes] = {}
    for chunk in call["body"].split(b"--" + boundary):
        head, separator, content = chunk.partition(b"\r\n\r\n")
        if not separator:
            continue
        for line in head.decode("latin-1").split("\r\n"):
            if 'name="' not in line.lower():
                continue
            name = line.split('name="', 1)[1].split('"', 1)[0]
            fields[name] = content.removesuffix(b"\r\n")
    return fields


def error_fields(error: BaseException | ErrorFields) -> ErrorFields:
    match error:
        case ErrorFields():
            return error
        case object():
            raise AssertionError("the realtime error carries no status")


def native_cause(error: BaseException) -> NativeRealtimeError:
    cause = error.__cause__
    match cause:
        case NativeRealtimeError():
            return cause
        case object():
            raise AssertionError("the realtime error carries no native cause")


def test_signature_matches_litellm() -> None:
    assert parameter_rows(inspect.signature(acreate_realtime_client_secret)) == (
        parameter_rows(inspect.signature(REFERENCE_SECRET.acreate_realtime_client_secret))
    )
    assert parameter_rows(
        inspect.signature(OURS.acreate_realtime_transcription_session)
    ) == parameter_rows(
        inspect.signature(REFERENCE_TRANSCRIPTION.acreate_realtime_transcription_session)
    )
    assert parameter_rows(inspect.signature(arealtime_calls)) == parameter_rows(
        inspect.signature(REFERENCE_CALLS.arealtime_calls)
    )
    assert inspect.iscoroutinefunction(acreate_realtime_client_secret)
    assert inspect.iscoroutinefunction(OURS.acreate_realtime_transcription_session)
    assert inspect.iscoroutinefunction(arealtime_calls)


def test_http_calls() -> None:
    transcription: dict[str, JsonValue] = {
        "input_audio_transcription": {"model": NESTED_MODEL}
    }
    with closing(RealtimeServer()) as server:
        ours_secret = asyncio.run(
            acreate_realtime_client_secret(
                model=MODEL,
                session={"type": "realtime", "instructions": INSTRUCTIONS},
                expires_after={"seconds": SECONDS},
                api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        theirs_secret = asyncio.run(
            REFERENCE_SECRET.acreate_realtime_client_secret(
                model=MODEL,
                session={"type": "realtime", "instructions": INSTRUCTIONS},
                expires_after={"seconds": SECONDS},
                api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        ours_secret_call = server.calls[-2]
        theirs_secret_call = server.calls[-1]
        ours_transcription = asyncio.run(
            acreate_realtime_transcription_session(
                model=TRANSCRIPTION_MODEL,
                transcription_session=transcription,
                api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        theirs_transcription = asyncio.run(
            REFERENCE_TRANSCRIPTION.acreate_realtime_transcription_session(
                model=TRANSCRIPTION_MODEL,
                transcription_session=transcription,
                api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        ours_transcription_call = server.calls[-2]
        theirs_transcription_call = server.calls[-1]
    assert ours_secret_call["path"] == theirs_secret_call["path"] == CLIENTS_PATH
    assert JSON.validate_json(ours_secret_call["body"]) == JSON.validate_json(
        theirs_secret_call["body"]
    )
    assert JSON.validate_json(ours_secret_call["body"]) == CLIENT_SECRET_REQUEST
    assert DUMP.validate_json(ours_secret.model_dump_json()) == DUMP.validate_python(
        theirs_secret.json()
    )
    assert DUMP.validate_json(ours_secret.model_dump_json()) == CLIENT_SECRET_BODY
    assert (
        ours_transcription_call["path"]
        == theirs_transcription_call["path"]
        == TRANSCRIPTION_PATH
    )
    assert JSON.validate_json(ours_transcription_call["body"]) == JSON.validate_json(
        theirs_transcription_call["body"]
    )
    assert JSON.validate_json(ours_transcription_call["body"]) == TRANSCRIPTION_REQUEST
    assert DUMP.validate_json(
        ours_transcription.model_dump_json()
    ) == DUMP.validate_python(theirs_transcription.json())
    assert DUMP.validate_json(ours_transcription.model_dump_json()) == TRANSCRIPTION_BODY


def test_calls_read_module_globals() -> None:
    our_key, our_base = betterlite.api_key, betterlite.api_base
    their_key, their_base = litellm.api_key, litellm.api_base
    with closing(RealtimeServer()) as server:
        try:
            betterlite.api_key, betterlite.api_base = GOOD_KEY, server.url
            litellm.api_key = GOOD_KEY
            litellm.api_base = server.url
            ours = asyncio.run(
                acreate_realtime_client_secret(
                    model=MODEL, session={"type": "realtime"}
                )
            )
            ours_call = server.calls[-1]
            theirs = asyncio.run(
                REFERENCE_SECRET.acreate_realtime_client_secret(
                    model=MODEL, session={"type": "realtime"}
                )
            )
            theirs_call = server.calls[-1]
        finally:
            betterlite.api_key, betterlite.api_base = our_key, our_base
            litellm.api_key = their_key
            litellm.api_base = their_base
    assert ours_call["path"] == theirs_call["path"] == CLIENTS_PATH
    assert JSON.validate_json(ours_call["body"]) == GLOBALS_REQUEST
    assert JSON.validate_json(ours_call["body"]) == JSON.validate_json(
        theirs_call["body"]
    )
    assert DUMP.validate_json(ours.model_dump_json()) == DUMP.validate_python(
        theirs.json()
    )
    assert DUMP.validate_json(ours.model_dump_json()) == CLIENT_SECRET_BODY


# opik's catalog arm starts its flush loop while each call's session is built on this thread
def test_named_callback_session() -> None:
    betterlite.callbacks.append("opik")
    try:
        test_http_calls()
    finally:
        betterlite.callbacks.remove("opik")


def test_realtime_calls() -> None:
    with closing(RealtimeServer()) as server:
        ours = asyncio.run(
            arealtime_calls(
                openai_ephemeral_key=EPHEMERAL_KEY,
                sdp_body=SDP_OFFER,
                model=MODEL,
                session={"instructions": INSTRUCTIONS},
                api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        ours_call = server.calls[-1]
        theirs = asyncio.run(
            REFERENCE_CALLS.arealtime_calls(
                openai_ephemeral_key=EPHEMERAL_KEY,
                sdp_body=SDP_OFFER,
                model=MODEL,
                session={"instructions": INSTRUCTIONS},
                api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        theirs_call = server.calls[-1]
    ours_fields = posted_fields(ours_call)
    theirs_fields = posted_fields(theirs_call)
    assert ours_call["path"] == theirs_call["path"] == CALLS_PATH
    assert ours == theirs.text == SDP_ANSWER
    assert ours_fields["sdp"] == theirs_fields["sdp"] == SDP_OFFER
    ours_session = JSON.validate_json(ours_fields["session"])
    assert ours_session == JSON.validate_json(theirs_fields["session"])
    assert ours_session == {
        "type": "realtime",
        "model": RESOLVED_MODEL,
        "instructions": INSTRUCTIONS,
    }


@pytest.mark.parametrize("case", ERROR_CASES)
def test_provider_error(case: ErrorCase) -> None:
    with closing(RealtimeServer()) as server:
        with pytest.raises(case["reference"]) as theirs:
            asyncio.run(
                REFERENCE_SECRET.acreate_realtime_client_secret(
                    model=case["model"],
                    api_base=server.url,
                    api_key=BAD_KEY,
                )
            )
        with pytest.raises(case["ours"]) as ours:
            asyncio.run(
                acreate_realtime_client_secret(
                    model=case["model"],
                    api_base=server.url,
                    api_key=BAD_KEY,
                )
            )
    assert error_fields(ours.value).status_code == UNAUTHORIZED
    assert error_fields(theirs.value).status_code == UNAUTHORIZED
    assert error_fields(ours.value).message == AUTH_TEXT
    assert error_fields(theirs.value).message == AUTH_TEXT
    assert ours.value.__class__.__name__ == theirs.value.__class__.__name__
    assert theirs.value.__class__.__name__ == case["name"]
    failure = FAILURE.validate_json(str(native_cause(ours.value)))
    assert failure["type"] == case["name"]
    assert failure["message"] == AUTH_TEXT
    assert failure["status_code"] == UNAUTHORIZED


def test_unsupported_objects() -> None:
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(acreate_realtime_client_secret(model=MODEL, client="client"))
    with pytest.raises(UnsupportedCallArgument, match="shared_session"):
        asyncio.run(acreate_realtime_transcription_session(shared_session="session"))
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(
            arealtime_calls(
                openai_ephemeral_key=EPHEMERAL_KEY,
                sdp_body=SDP_OFFER,
                client="client",
            )
        )


TIMEOUT: Final = 20.0
CLOSE_CODE: Final = 1000
ABNORMAL_CLOSE_CODE: Final = 1006
REFUSAL_CLOSE_CODE: Final = 1008
CLOSE_REASON: Final = "done"
CLIENT_TEXT: Final = '{"type":"input_audio_buffer.append","audio":"aGk="}'
SERVER_TEXT: Final = '{"type":"response.text.delta","delta":"hi"}'
SETUP_COMPLETE: Final = '{"setupComplete":{}}'
GEMINI_MODEL: Final = "gemini/gemini-2.0-flash-live-001"
GEMINI_RESOLVED: Final = "gemini-2.0-flash-live-001"
GEMINI_KEY: Final = "sk-gemini"
LIVE_PATH: Final = (
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
)
HANDSHAKE_MESSAGE: Final = "Upstream realtime handshake rejected with HTTP 401"
HANDSHAKE_EVENT: Final[dict[str, JsonValue]] = {
    "type": "error",
    "error": {"type": "server_error", "message": HANDSHAKE_MESSAGE},
}
GEMINI_SETUP: Final[dict[str, JsonValue]] = {
    "setup": {
        "model": f"models/{GEMINI_RESOLVED}",
        "generationConfig": {"responseModalities": ["AUDIO"]},
        "inputAudioTranscription": {},
    }
}
BOUND: Final[TypeAdapter[tuple[str, int]]] = TypeAdapter(tuple[str, int])


def bound_url(server: Server) -> str:
    bound = BOUND.validate_python(next(iter(server.sockets)).getsockname())
    return f"http://{bound[0]}:{bound[1]}"


# the local server a session dials, recording its requests and answering as the provider would
class StandIn:
    def __init__(
        self,
        *,
        reply: str | None = None,
        unauthorized: bool = False,
        close_on_open: bool = False,
        close_after_reply: bool = False,
    ) -> None:
        self.paths: list[str] = []
        self.authorizations: list[str | None] = []
        self.received: list[str | bytes] = []
        self.reply: str | None = reply
        self.unauthorized: bool = unauthorized
        self.close_on_open: bool = close_on_open
        self.close_after_reply: bool = close_after_reply
        self.connected: asyncio.Event = asyncio.Event()
        self.finished: asyncio.Event = asyncio.Event()
        self.close_code: int | None = None

    def reject(self, connection: ServerConnection, request: Request) -> Response | None:
        self.paths.append(request.path)
        self.authorizations.append(request.headers.get("Authorization"))
        if self.unauthorized:
            self.finished.set()
            return connection.respond(HTTPStatus.UNAUTHORIZED, "")
        return None

    async def handle(self, connection: ServerConnection) -> None:
        self.connected.set()
        try:
            await self.answer(connection)
        finally:
            self.close_code = connection.close_code
            self.finished.set()

    async def answer(self, connection: ServerConnection) -> None:
        if self.close_on_open:
            await connection.close(CLOSE_CODE, CLOSE_REASON)
            return
        async for frame in connection:
            self.received.append(frame)
            if self.reply is not None:
                await connection.send(self.reply)
            if self.close_after_reply:
                await connection.close(CLOSE_CODE, CLOSE_REASON)
                return


# the client websocket _arealtime drives: three methods over queues, so a test sees every frame
class FakeSocket(RealtimeWebSocket):
    def __init__(self) -> None:
        self.received: list[str] = []
        self.closed: list[tuple[int, str | None]] = []
        self.incoming: asyncio.Queue[str] = asyncio.Queue()
        self.waiting: asyncio.Event = asyncio.Event()

    @override
    async def receive_text(self) -> str:
        self.waiting.set()
        return await self.incoming.get()

    @override
    async def send_text(self, data: str) -> None:
        self.received.append(data)

    @override
    async def close(self, code: int, reason: str | None = None) -> None:
        self.closed.append((code, reason))


class TextWebSocket(Protocol):
    async def receive_text(self) -> str: ...

    async def send_text(self, _data: str) -> None: ...


# fastapi's WebSocket carries close; the refusal test drops this class's close before the call
class NoClose(TextWebSocket):
    @override
    async def receive_text(self) -> str:
        return CLIENT_TEXT

    @override
    async def send_text(self, _data: str) -> None:
        pass

    async def close(self, _code: int, _reason: str | None = None) -> None:
        pass


class RealtimeCall(Protocol):
    def __call__(
        self, *, model: str, websocket: FakeSocket, api_base: str, api_key: str
    ) -> Coroutine[None, None, None]: ...


# one session against a local stand-in: the test configures it, this runs or cancels the call
async def websocket_session(
    fake: FakeSocket,
    stand_in: StandIn,
    route: tuple[str, str] = (MODEL, GOOD_KEY),
    *,
    cancel: bool = False,
    call: RealtimeCall = _arealtime,
) -> StandIn:
    model, api_key = route
    async with serve(stand_in.handle, HOST, 0, process_request=stand_in.reject) as server:
        session = call(
            model=model,
            websocket=fake,
            api_base=bound_url(server),
            api_key=api_key,
        )
        if cancel:
            task = asyncio.create_task(session)
            await asyncio.wait_for(stand_in.connected.wait(), TIMEOUT)
            await asyncio.wait_for(fake.waiting.wait(), TIMEOUT)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        else:
            await asyncio.wait_for(session, TIMEOUT)
        await asyncio.wait_for(stand_in.finished.wait(), TIMEOUT)
    return stand_in


def test_realtime_websocket_relays() -> None:
    fake = FakeSocket()
    fake.incoming.put_nowait(CLIENT_TEXT)
    stand_in = StandIn(reply=SERVER_TEXT, close_after_reply=True)
    asyncio.run(websocket_session(fake, stand_in))
    assert stand_in.received == [CLIENT_TEXT]
    assert stand_in.authorizations == [f"Bearer {GOOD_KEY}"]
    assert fake.received == [SERVER_TEXT]


# the session drops the provider socket unanswered, so the stand-in sees 1006 (B10212.yaml)
def test_realtime_websocket_closes() -> None:
    fake = FakeSocket()
    stand_in = StandIn(close_on_open=True)
    asyncio.run(websocket_session(fake, stand_in))
    assert not fake.received
    assert fake.closed == [(CLOSE_CODE, CLOSE_REASON)]
    assert stand_in.close_code == ABNORMAL_CLOSE_CODE


def test_realtime_websocket_refuse() -> None:
    fake = FakeSocket()
    stand_in = StandIn(unauthorized=True)
    asyncio.run(websocket_session(fake, stand_in))
    assert len(stand_in.paths) == 1
    assert len(fake.received) == 1
    assert JSON.validate_json(fake.received[0]) == HANDSHAKE_EVENT
    assert fake.closed == [(REFUSAL_CLOSE_CODE, HANDSHAKE_MESSAGE)]


def test_realtime_websocket_cancel() -> None:
    fake = FakeSocket()
    stand_in = StandIn()
    asyncio.run(websocket_session(fake, stand_in, cancel=True))
    assert not fake.closed
    assert stand_in.close_code == CLOSE_CODE


def test_realtime_websocket_reject() -> None:
    del NoClose.close
    with pytest.raises(UnsupportedCallArgument, match="websocket"):
        asyncio.run(_arealtime(model=MODEL, websocket=NoClose()))
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(_arealtime(model=MODEL, websocket=FakeSocket(), client="client"))


def test_realtime_websocket_gemini(monkeypatch: pytest.MonkeyPatch) -> None:
    # a local stand-in has no TLS, so verification is off and B10211 dials a plain ws:// socket
    monkeypatch.setenv("SSL_VERIFY", "false")
    fake = FakeSocket()
    stand_in = StandIn(reply=SETUP_COMPLETE, close_after_reply=True)
    asyncio.run(websocket_session(fake, stand_in, (GEMINI_MODEL, GEMINI_KEY)))
    assert len(stand_in.paths) == 1
    assert stand_in.paths[0].startswith(LIVE_PATH)
    assert f"key={GEMINI_KEY}" in stand_in.paths[0]
    assert JSON.validate_json(stand_in.received[0]) == GEMINI_SETUP
    created = False
    for frame in fake.received:
        match JSON.validate_json(frame):
            case {"type": "session.created", "session": {"modalities": ["audio"]}}:
                created = True
            case object():
                continue
    assert created, "the client received no session.created"


COST_ROUTE: Final = ("openai/gpt-realtime", GOOD_KEY)
PRINT_PAYLOAD: Final = "LITELLM_PRINT_STANDARD_LOGGING_PAYLOAD"
POLL_SECONDS: Final = 0.05
SESSION_CREATED: Final[dict[str, JsonValue]] = {
    "type": "session.created",
    "event_id": "event-1",
    "session": {"id": SESSION_ID, "object": "realtime.session", "model": "gpt-realtime"},
}
RESPONSE_DONE: Final[dict[str, JsonValue]] = {
    "type": "response.done",
    "event_id": "event-2",
    "response": {
        "id": "resp-1",
        "object": "realtime.response",
        "status": "completed",
        "output": [],
        "usage": {
            "total_tokens": 15,
            "input_tokens": 10,
            "output_tokens": 5,
            "input_token_details": {"text_tokens": 10, "audio_tokens": 0},
            "output_token_details": {"text_tokens": 5, "audio_tokens": 0},
        },
    },
}
COST_EVENTS: Final = (json.dumps(SESSION_CREATED), json.dumps(RESPONSE_DONE))


class PrintedPayload(TypedDict):
    response_cost: float


PRINTED: Final[TypeAdapter[PrintedPayload]] = TypeAdapter(PrintedPayload)


# a provider that opens the session with its model, answers one response with usage, then closes
class PricedStandIn(StandIn):
    @override
    async def answer(self, connection: ServerConnection) -> None:
        for frame in COST_EVENTS:
            await connection.send(frame)
        await connection.close(CLOSE_CODE, CLOSE_REASON)


# the success log runs on a worker after the socket closes; a second payload fails the parse
async def printed_payload(capfd: pytest.CaptureFixture[str], earlier: str) -> PrintedPayload:
    printed = earlier
    async with asyncio.timeout(TIMEOUT):
        while '"response_cost"' not in printed or not printed.endswith("\n"):
            await asyncio.sleep(POLL_SECONDS)
            printed += capfd.readouterr().out
    return PRINTED.validate_json(printed)


class RealtimeModule(Protocol):
    def __getattr__(self, name: str) -> RealtimeCall: ...


REFERENCE_REALTIME: RealtimeModule = importlib.import_module("litellm")
REFERENCE_AREALTIME: Final = REFERENCE_REALTIME._arealtime  # noqa: SLF001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/realtime_api/main.py#L348-L360


async def session_costs(
    capfd: pytest.CaptureFixture[str], monkeypatch: pytest.MonkeyPatch
) -> tuple[PrintedPayload, PrintedPayload]:
    await websocket_session(FakeSocket(), PricedStandIn(), COST_ROUTE)
    silent = capfd.readouterr().out
    monkeypatch.setenv(PRINT_PAYLOAD, "1")
    await websocket_session(FakeSocket(), PricedStandIn(), COST_ROUTE)
    ours = await printed_payload(capfd, silent)
    await websocket_session(FakeSocket(), PricedStandIn(), COST_ROUTE, call=REFERENCE_AREALTIME)
    theirs = await printed_payload(capfd, "")
    return ours, theirs


# the Rust payload is written to file descriptor 1, so capfd reads it; capsys would stay empty
def test_realtime_websocket_cost(
    monkeypatch: pytest.MonkeyPatch, capfd: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.delenv(PRINT_PAYLOAD, raising=False)
    ours, theirs = asyncio.run(session_costs(capfd, monkeypatch))
    assert theirs["response_cost"] > 0
    assert ours["response_cost"] == pytest.approx(theirs["response_cost"])


class LoggedPayload(TypedDict):
    call_type: str
    response_cost: float
    prompt_tokens: int
    completion_tokens: int
    total_tokens: int


class LoggedEvent(TypedDict):
    type: str


class LoggedSuccess(TypedDict):
    call_type: str
    tokens: tuple[int, int, int]
    response_class: str
    events: list[str]


LOGGED_PAYLOAD: Final[TypeAdapter[LoggedPayload]] = TypeAdapter(LoggedPayload)
LOGGED_EVENTS: Final[TypeAdapter[list[LoggedEvent]]] = TypeAdapter(list[LoggedEvent])


# what a session's CustomLogger and its success function saw, with an event for each
class SuccessLog:
    def __init__(self) -> None:
        self.logged: list[LoggedSuccess] = []
        self.called: list[LoggedSuccess] = []
        self.costs: list[float] = []
        self.logger_done: asyncio.Event = asyncio.Event()
        self.function_done: asyncio.Event = asyncio.Event()

    def record(self, kwargs: Mapping[str, JsonValue], response_obj: JsonValue) -> LoggedSuccess:
        payload = LOGGED_PAYLOAD.validate_python(kwargs["standard_logging_object"])
        self.costs.append(payload["response_cost"])
        events = LOGGED_EVENTS.validate_python(response_obj)
        tokens = (payload["prompt_tokens"], payload["completion_tokens"], payload["total_tokens"])
        return LoggedSuccess(
            call_type=payload["call_type"],
            tokens=tokens,
            response_class=type(response_obj).__name__,
            events=[event["type"] for event in events],
        )

    def logger_success(self, kwargs: Mapping[str, JsonValue], response_obj: JsonValue) -> None:
        self.logged.append(self.record(kwargs, response_obj))
        self.logger_done.set()

    # LiteLLM's function shape, which CustomLogger.async_log_event calls positionally
    async def __call__(
        self,
        kwargs: dict[str, JsonValue],
        response_obj: JsonValue,
        _start_time: datetime,
        _end_time: datetime,
    ) -> None:
        self.called.append(self.record(kwargs, response_obj))
        self.function_done.set()


class OurLogger(CustomLogger):
    log: SuccessLog

    @override
    async def async_log_success_event(
        self,
        kwargs: Mapping[str, JsonValue],
        response_obj: JsonValue,
        start_time: datetime,
        end_time: datetime,
    ) -> None:
        self.log.logger_success(kwargs, response_obj)


class TheirLogger(ReferenceLogger):
    log: SuccessLog

    @override
    async def async_log_success_event(
        self,
        kwargs: Mapping[str, JsonValue],
        response_obj: JsonValue,
        start_time: datetime,
        end_time: datetime,
    ) -> None:
        self.log.logger_success(kwargs, response_obj)


Registered: TypeAlias = OurLogger | TheirLogger | SuccessLog


class CallbackLists(Protocol):
    def __getattr__(self, name: str) -> list[Registered]: ...


# function_setup copies litellm.callbacks into every list, so cleanup goes through its manager
class CallbackManager(Protocol):
    def remove_callback_from_all_lists(self, obj: Registered) -> None: ...
    # ast-grep-ignore: no-long-names
    def remove_callback_from_list_by_object(
        self, callback_list: list[Registered], obj: Registered, *, require_self: bool
    ) -> None: ...


class ManagerModule(Protocol):
    def __getattr__(self, name: str) -> CallbackManager: ...


OUR_LISTS: Final[CallbackLists] = importlib.import_module("betterlite")
THEIR_LISTS: Final[CallbackLists] = importlib.import_module("litellm")
THEIR_MANAGER: Final[ManagerModule] = importlib.import_module("litellm")


async def logged_session(call: RealtimeCall, log: SuccessLog) -> None:
    await websocket_session(FakeSocket(), PricedStandIn(), COST_ROUTE, call=call)
    await asyncio.wait_for(log.logger_done.wait(), TIMEOUT)
    await asyncio.wait_for(log.function_done.wait(), TIMEOUT)


# Rust reads betterlite's lists at the call and changes none of them
def our_run(log: SuccessLog) -> None:
    logger = OurLogger()
    logger.log = log
    OUR_LISTS.callbacks.append(logger)
    OUR_LISTS.success_callback.append(log)
    try:
        asyncio.run(logged_session(_arealtime, log))
    finally:
        OUR_LISTS.callbacks.remove(logger)
        OUR_LISTS.success_callback.remove(log)


def their_run(log: SuccessLog) -> None:
    logger = TheirLogger()
    logger.log = log
    THEIR_LISTS.callbacks.append(logger)
    THEIR_LISTS.success_callback.append(log)
    manager = THEIR_MANAGER.logging_callback_manager
    try:
        asyncio.run(logged_session(REFERENCE_AREALTIME, log))
    finally:
        manager.remove_callback_from_all_lists(logger)
        manager.remove_callback_from_all_lists(log)
        manager.remove_callback_from_list_by_object(
            THEIR_LISTS.input_callback, logger, require_self=False
        )


# ast-grep-ignore: no-long-names
def test_realtime_custom_logger_callbacks() -> None:
    ours, theirs = SuccessLog(), SuccessLog()
    our_run(ours)
    their_run(theirs)
    assert theirs.costs[0] > 0
    assert ours.costs == pytest.approx(theirs.costs)
    assert ours.logged == theirs.logged
    assert ours.called == theirs.called
