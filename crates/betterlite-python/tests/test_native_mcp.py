import asyncio
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, NotRequired, Self, TypedDict

import pytest
from mcp_server import (
    INSTRUCTIONS,
    NORMAL,
    REFUSE,
    SLOW,
    UNAUTHORIZED_MODE,
    Message,
    Server,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from betterlite import _native

HOST = "127.0.0.1"
OK = 200


class ToolFunction(TypedDict):
    name: str
    arguments: str


class ToolCall(TypedDict):
    id: str
    type: str
    function: ToolFunction


class ChatMessage(TypedDict, total=False):
    role: str
    content: str | None
    tool_calls: list[ToolCall]


class Choice(TypedDict):
    index: int
    message: ChatMessage
    finish_reason: str | None


class CompletionPayload(TypedDict):
    id: str
    object: str
    created: int
    model: str
    choices: list[Choice]


class ChatBody(TypedDict):
    messages: list[ChatMessage]
    stream: NotRequired[bool]
    _skip_mcp_handler: NotRequired[bool]


class Chapter(TypedDict):
    message: ChatMessage


class Answer(TypedDict):
    choices: list[Chapter]


SEARCH_ARGUMENTS: dict[str, str] = {"q": "x"}
TOOL_CALL_ANSWER: CompletionPayload = {
    "id": "chatcmpl-1",
    "object": "chat.completion",
    "created": 1700000000,
    "model": "gpt-4o",
    "choices": [
        {
            "index": 0,
            "message": {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "fake-search",
                            "arguments": json.dumps(SEARCH_ARGUMENTS),
                        },
                    }
                ],
            },
            "finish_reason": "tool_calls",
        }
    ],
}
TOOL_CALL_COMPLETION = json.dumps(TOOL_CALL_ANSWER)
FINAL_ANSWER: CompletionPayload = {
    "id": "chatcmpl-2",
    "object": "chat.completion",
    "created": 1700000001,
    "model": "gpt-4o",
    "choices": [
        {
            "index": 0,
            "message": {"role": "assistant", "content": "done"},
            "finish_reason": "stop",
        }
    ],
}
FINAL_COMPLETION = json.dumps(FINAL_ANSWER)


class FakeOpenAi(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self) -> None:
        super().__init__((HOST, 0), _OpenAiHandler)
        self.bodies: list[ChatBody] = []
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()
        _OpenAiHandler.recording = self

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}/v1"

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


class _OpenAiHandler(BaseHTTPRequestHandler):
    recording: ClassVar[FakeOpenAi | None] = None

    def do_POST(self) -> None:
        server = self._server()
        declared = self.headers.get("Content-Length")
        length = 0 if declared is None else int(declared)
        body = TypeAdapter(ChatBody).validate_json(self.rfile.read(length))
        with server.lock:
            server.bodies.append(body)
        called = any(message.get("role") == "tool" for message in body["messages"])
        payload = FINAL_COMPLETION if called else TOOL_CALL_COMPLETION
        raw = payload.encode()
        self.send_response(OK)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _server(self) -> FakeOpenAi:
        server = _OpenAiHandler.recording
        if server is None:
            raise RuntimeError("the handler is not on a FakeOpenAi")
        return server


def response_text(result: str | _native.NativeChatStream) -> str:
    match result:
        case str():
            return result
        case _native.NativeChatStream():
            raise AssertionError("a plain call answered with a stream")


def mcp_session(server: Server, openai: FakeOpenAi) -> _native.NativeSession:
    mcp_servers: dict[str, JsonValue] = {
        "fake": {
            "url": server.url,
            "transport": "http",
            "auth_type": "none",
        }
    }
    environment: dict[str, JsonValue] = {
        "OPENAI_API_BASE": openai.url,
        "OPENAI_API_KEY": "sk-test",
    }
    settings: dict[str, JsonValue] = {
        "environment": environment,
        "mcp_servers": mcp_servers,
    }
    return _native.NativeSession(json.dumps(settings))


def mcp_request() -> str:
    arguments: dict[str, JsonValue] = {
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {
                "type": "mcp",
                "server_url": "litellm_proxy/mcp/fake",
                "require_approval": "never",
            }
        ],
    }
    wire: dict[str, JsonValue] = {"arguments": arguments, "settings": {}}
    return json.dumps(wire)


def answer_text(text: str) -> str:
    answer = TypeAdapter(Answer).validate_json(text)
    content = answer["choices"][0]["message"].get("content")
    if content is None:
        raise AssertionError("the answer carries no content")
    return content


async def async_mcp_call(
    session: _native.NativeSession, request: str
) -> str | _native.NativeChatStream:
    answer: str | _native.NativeChatStream = await session.acompletion(request)
    return answer


async def two_concurrent_calls(
    server: Server, openai: FakeOpenAi
) -> list[str | _native.NativeChatStream]:
    return list(
        await asyncio.gather(
            mcp_session(server, openai).acompletion(mcp_request()),
            mcp_session(server, openai).acompletion(mcp_request()),
        )
    )


def two_sequential_answers(server: Server, openai: FakeOpenAi) -> list[str]:
    first = answer_text(response_text(mcp_session(server, openai).completion(mcp_request())))
    second = answer_text(response_text(mcp_session(server, openai).completion(mcp_request())))
    return [first, second]


def tool_loop(server: Server, openai: FakeOpenAi) -> tuple[str, list[ChatBody], list[str]]:
    session = mcp_session(server, openai)
    text = response_text(session.completion(mcp_request()))
    return answer_text(text), openai.bodies, server.record.methods

BEARER = "tok-1"
MODEL_CALLS = 2
REPEATED_CALLS = 2
DEFAULT_TIMEOUT = 5.0
SHORT_TIMEOUT = 0.2
PAGES = 2
FINGERPRINT_LENGTH = 64
INTERNAL_ERROR = -32603
DENIED_CODE = -32602
UPDATED_AUTH = "next-value"
DROP_POLLS = 1000
DROP_POLL_SECONDS = 0.01


class Tool(TypedDict):
    name: str
    description: str | None
    inputSchema: dict[str, JsonValue] | None


class OpenAiFunction(TypedDict):
    name: str
    description: str
    parameters: dict[str, JsonValue]
    strict: bool


class OpenAiTool(TypedDict):
    type: str
    function: OpenAiFunction


class ResponsesTool(TypedDict):
    name: str
    description: str
    parameters: dict[str, JsonValue]
    strict: bool
    type: str


class Page(TypedDict):
    tools: list[Tool]
    nextCursor: str | None


class Prompt(TypedDict):
    name: str


class Resource(TypedDict):
    uri: str


class ResourceTemplate(TypedDict):
    uriTemplate: str


class TextBlock(TypedDict):
    type: str
    text: str


class ToolResult(TypedDict):
    content: list[TextBlock]
    isError: bool


def settings_for(server: Server, *, timeout: float = DEFAULT_TIMEOUT) -> str:
    settings: dict[str, JsonValue] = {
        "server_url": server.url,
        "auth_type": "bearer_token",
        "auth_value": BEARER,
        "timeout": timeout,
    }
    return json.dumps(settings)


def client_for(server: Server, *, timeout: float = DEFAULT_TIMEOUT) -> _native.NativeMcpClient:
    settings = settings_for(server, timeout=timeout)
    return _native.NativeMcpClient(settings)


def pages_of(text: str) -> Page:
    adapter = TypeAdapter(Page)
    return adapter.validate_json(text)


def tool_result_of(text: str) -> ToolResult:
    adapter = TypeAdapter(ToolResult)
    return adapter.validate_json(text)


def error_of(text: str) -> dict[str, JsonValue]:
    adapter = TypeAdapter(dict[str, JsonValue])
    return adapter.validate_json(text)


async def call_then_instructions(
    client: _native.NativeMcpClient, request: str
) -> tuple[str, str | None]:
    text = await client.call_tool(request)
    return text, client.instructions()


async def pages_flow(server: Server) -> tuple[list[Tool], list[str], str | None]:
    client = client_for(server)
    text = await client.list_tools()
    tools = TypeAdapter(list[Tool]).validate_json(text)
    return tools, server.record.methods, server.record.headers.get("authorization")


async def prompt_flow(server: Server) -> tuple[str, str]:
    client = client_for(server)
    prompts = await client.list_prompts()
    request: dict[str, JsonValue] = {"name": "greet"}
    prompt = await client.get_prompt(json.dumps(request))
    return prompts, prompt


async def resource_flow(server: Server) -> tuple[str, str, str]:
    client = client_for(server)
    resources = await client.list_resources()
    templates = await client.list_resource_templates()
    read = await client.read_resource("file:///notes.txt")
    return resources, templates, read


async def fingerprint_flow(server: Server) -> tuple[str, str, str | None]:
    client = client_for(server)
    first = await client.discovery_auth_fingerprint()
    await client.update_auth_value(json.dumps(UPDATED_AUTH))
    second = await client.discovery_auth_fingerprint()
    await client.list_tools()
    header = server.record.headers.get("authorization")
    return first, second, header


async def swallowed_flow(server: Server) -> tuple[str, str]:
    client = client_for(server)
    tools = await client.list_tools()
    request: dict[str, JsonValue] = {"name": "search"}
    result = await client.call_tool(json.dumps(request))
    return tools, result


async def list_failure(client: _native.NativeMcpClient) -> str:
    try:
        await client.list_tools(raise_on_error=True)
    except _native.NativeMcpError as raised:
        return str(raised)
    raise AssertionError("the server failure became a result")


async def call_failure(client: _native.NativeMcpClient, request: str) -> str:
    try:
        await client.call_tool(request)
    except _native.NativeMcpError as raised:
        return str(raised)
    raise AssertionError("the server failure became a result")


async def session_flow(server: Server) -> tuple[Page, Page, ToolResult, ToolResult, str]:
    client = client_for(server)
    session = await client.open_session()
    first = pages_of(await session.list_tools_page())
    second = pages_of(await session.list_tools_page("page2"))
    call_arguments: dict[str, JsonValue] = {}
    call_request: dict[str, JsonValue] = {"name": "search", "arguments": call_arguments}
    called = tool_result_of(await session.call_tool(json.dumps(call_request)))
    function_arguments: dict[str, JsonValue] = {"key": "value"}
    function: dict[str, JsonValue] = {
        "name": "fetch",
        "arguments": json.dumps(function_arguments),
    }
    openai_request: dict[str, JsonValue] = {"function": function}
    openai = tool_result_of(await session.call_openai_tool(json.dumps(openai_request)))
    await session.aclose()
    closed: str | None = None
    try:
        await session.list_tools_page()
    except _native.NativeMcpError as raised:
        closed = str(raised)
    if closed is None:
        raise AssertionError("a closed session answered a call")
    return first, second, called, openai, closed


async def load_both(server: Server) -> tuple[str, str]:
    client = client_for(server)
    session = await client.open_session()
    mcp = await session.load_tools("mcp")
    openai = await session.load_tools("openai")
    await session.aclose()
    return mcp, openai


async def drop_session_flow(server: Server) -> str | None:
    client = client_for(server)
    # the session handle is this statement's discarded result, so dropping it cancels its task
    await client.open_session()
    # drive records the instructions only after the dropped session's task has ended
    for _ in range(DROP_POLLS):
        if client.instructions() is not None:
            break
        await asyncio.sleep(DROP_POLL_SECONDS)
    return client.instructions()


def test_client_calls_pages() -> None:
    with Server() as server:
        tools, listed, authorization = asyncio.run(pages_flow(server))
    assert [tool["name"] for tool in tools] == ["search", "fetch"]
    assert listed.count("tools/list") == PAGES
    assert authorization == f"Bearer {BEARER}"


def test_client_calls_tool() -> None:
    with Server() as server:
        client = client_for(server)
        assert client.instructions() is None
        arguments: dict[str, JsonValue] = {"q": "x"}
        request: dict[str, JsonValue] = {"name": "search", "arguments": arguments}
        text, instructions = asyncio.run(call_then_instructions(client, json.dumps(request)))
    result = tool_result_of(text)
    assert result["content"][0]["text"] == "called search"
    assert instructions == "follow the map"


def test_client_calls_prompts() -> None:
    with Server() as server:
        prompts, prompt = asyncio.run(prompt_flow(server))
        resources, templates, read = asyncio.run(resource_flow(server))
    found_prompts = TypeAdapter(list[Prompt]).validate_json(prompts)
    found_resources = TypeAdapter(list[Resource]).validate_json(resources)
    found_templates = TypeAdapter(list[ResourceTemplate]).validate_json(templates)
    assert found_prompts[0]["name"] == "greet"
    assert "hi there" in prompt
    assert found_resources[0]["uri"] == "file:///notes.txt"
    assert found_templates[0]["uriTemplate"] == "file:///{name}"
    assert "body" in read


def test_client_calls_fingerprint() -> None:
    with Server() as server:
        first, second, authorization = asyncio.run(fingerprint_flow(server))
    assert len(first) == FINGERPRINT_LENGTH
    assert first != second
    assert authorization == f"Bearer {UPDATED_AUTH}"


def test_client_calls_swallowed() -> None:
    with Server(mode=REFUSE) as server:
        tools, result = asyncio.run(swallowed_flow(server))
    assert TypeAdapter(list[Tool]).validate_json(tools) == []
    assert tool_result_of(result)["isError"] is True


def test_transforms_shapes() -> None:
    properties: dict[str, JsonValue] = {}
    schema: dict[str, JsonValue] = {"type": "object", "properties": properties}
    tool: dict[str, JsonValue] = {
        "name": "search",
        "description": "finds things",
        "inputSchema": schema,
    }
    openai = TypeAdapter(OpenAiTool).validate_json(
        _native.tool_to_openai(json.dumps(tool))
    )
    responses = TypeAdapter(ResponsesTool).validate_json(
        _native.tool_to_responses(json.dumps(tool))
    )
    anthropic = TypeAdapter(dict[str, JsonValue]).validate_json(
        _native.tool_to_anthropic(json.dumps(tool))
    )
    assert openai["type"] == "function"
    assert openai["function"]["name"] == "search"
    assert responses["name"] == "search"
    assert responses["type"] == "function"
    assert anthropic["name"] == "search"


def test_transforms_schema() -> None:
    properties: dict[str, JsonValue] = {}
    schema: dict[str, JsonValue] = {"properties": properties}
    normalized = TypeAdapter(dict[str, JsonValue]).validate_json(
        _native.normalize_input_schema(json.dumps(schema))
    )
    empty = TypeAdapter(dict[str, JsonValue]).validate_json(
        _native.normalize_input_schema(None)
    )
    assert normalized["type"] == "object"
    assert empty["type"] == "object"
    assert empty["properties"] == {}


def test_transforms_call_request() -> None:
    arguments: dict[str, JsonValue] = {"key": "value"}
    function: dict[str, JsonValue] = {
        "name": "fetch",
        "arguments": json.dumps(arguments),
    }
    call: dict[str, JsonValue] = {"function": function}
    request = TypeAdapter(dict[str, JsonValue]).validate_json(
        _native.tool_call_to_mcp(json.dumps(call))
    )
    assert request["name"] == "fetch"
    assert request["arguments"] == {"key": "value"}


def test_session_lists_and_closes() -> None:
    with Server() as server:
        first, second, called, openai, closed = asyncio.run(session_flow(server))
        methods = server.record.methods
    assert [tool["name"] for tool in first["tools"]] == ["search"]
    assert first["nextCursor"] == "page2"
    assert [tool["name"] for tool in second["tools"]] == ["fetch"]
    assert called["content"][0]["text"] == "called search"
    assert openai["content"][0]["text"] == "called fetch"
    assert methods.count("tools/call") == PAGES
    payload = TypeAdapter(dict[str, JsonValue]).validate_json(closed)
    assert payload["type"] == "RuntimeError"


def test_session_load_formats() -> None:
    with Server() as server:
        mcp, openai = asyncio.run(load_both(server))
    mcp_tools = TypeAdapter(list[Tool]).validate_json(mcp)
    openai_tools = TypeAdapter(list[OpenAiTool]).validate_json(openai)
    assert [tool["name"] for tool in mcp_tools] == ["search", "fetch"]
    assert openai_tools[0]["type"] == "function"


def test_session_drop_closes() -> None:
    with Server() as server:
        instructions = asyncio.run(drop_session_flow(server))
    assert instructions == INSTRUCTIONS.strip()


def test_errors_unauthorized() -> None:
    with Server(mode=UNAUTHORIZED_MODE) as server:
        client = client_for(server)
        text = asyncio.run(list_failure(client))
    payload = error_of(text)
    assert payload["type"] == "McpError"
    assert payload["code"] == INTERNAL_ERROR


def test_errors_keeps_code() -> None:
    with Server(mode=REFUSE) as server:
        client = client_for(server)
        request: dict[str, JsonValue] = {"name": "search", "raise_on_error": True}
        text = asyncio.run(call_failure(client, json.dumps(request)))
    payload = error_of(text)
    assert payload["type"] == "McpError"
    assert payload["code"] == DENIED_CODE


def test_errors_timeout() -> None:
    with Server(mode=SLOW) as server:
        client = client_for(server, timeout=SHORT_TIMEOUT)
        text = asyncio.run(list_failure(client))
    assert error_of(text)["type"] == "TimeoutError"


def test_errors_bad_settings() -> None:
    settings: dict[str, JsonValue] = {"auth_type": "oauth_delegate"}
    with pytest.raises(_native.NativeMcpError) as raised:
        _native.NativeMcpClient(json.dumps(settings))
    assert error_of(str(raised.value))["type"] == "ValueError"


def test_errors_bad_request() -> None:
    with Server(mode=NORMAL) as server:
        client = client_for(server)
        text = asyncio.run(call_failure(client, "{"))
    assert error_of(text)["type"] == "ValueError"


def test_completion_runs_mcp_loop() -> None:
    with Server() as server, FakeOpenAi() as openai:
        content, bodies, methods = tool_loop(server, openai)
    assert content == "done"
    assert len(bodies) == MODEL_CALLS
    follow_up = bodies[1]["messages"]
    assert any(message.get("role") == "tool" for message in follow_up)
    assert methods.count("tools/list") >= 1
    assert methods.count("tools/call") == 1


def test_async_runs_mcp_loop() -> None:
    with Server() as server, FakeOpenAi() as openai:
        session = mcp_session(server, openai)
        text = asyncio.run(async_mcp_call(session, mcp_request()))
        bodies = openai.bodies
        methods = server.record.methods
    assert response_text(text) == "done"
    assert len(bodies) == MODEL_CALLS
    assert methods.count("tools/call") == 1


def test_two_calls_both_use_mcp() -> None:
    with Server() as server, FakeOpenAi() as openai:
        answers = two_sequential_answers(server, openai)
        calls = server.record.methods.count("tools/call")
    assert answers == ["done", "done"]
    assert calls == REPEATED_CALLS


def test_two_concurrent_calls() -> None:
    with Server() as server, FakeOpenAi() as openai:
        answers = asyncio.run(two_concurrent_calls(server, openai))
        methods = server.record.methods
    assert [answer_text(response_text(answer)) for answer in answers] == ["done", "done"]
    assert methods.count("tools/call") == REPEATED_CALLS


class DelayedMcp(Server):
    def __init__(self) -> None:
        super().__init__()
        self.tool_started = threading.Event()
        self.tool_release = threading.Event()
        self.delete_started = threading.Event()
        self.delete_release = threading.Event()
        self.delete_finished = threading.Event()
        self.RequestHandlerClass = _DelayedMcpHandler
        _DelayedMcpHandler.recording = self


class _DelayedMcpHandler(BaseHTTPRequestHandler):
    recording: ClassVar[DelayedMcp | None] = None

    def do_POST(self) -> None:
        server = self._server()
        declared = self.headers.get("Content-Length")
        length = 0 if declared is None else int(declared)
        message = TypeAdapter(Message).validate_json(self.rfile.read(length))
        result: dict[str, JsonValue]
        method = message["method"]
        if method == "initialize":
            result = {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "delayed", "version": "1"},
            }
        elif method == "tools/list":
            result = {"tools": [{"name": "search", "inputSchema": {"type": "object"}}]}
        elif method == "tools/call":
            server.tool_started.set()
            server.tool_release.wait(DEFAULT_TIMEOUT)
            result = {"content": [{"type": "text", "text": "done"}], "isError": False}
        else:
            self._reply(202, b"")
            return
        payload = {"jsonrpc": "2.0", "id": message.get("id"), "result": result}
        self._reply(OK, json.dumps(payload).encode())

    def do_GET(self) -> None:
        self.send_response(OK)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_DELETE(self) -> None:
        server = self._server()
        if server.tool_started.is_set():
            server.delete_started.set()
            server.delete_release.wait(DEFAULT_TIMEOUT)
            server.delete_finished.set()
        self._reply(OK, b"")

    def _reply(self, status: int, payload: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Mcp-Session-Id", "delayed-session")
        self.end_headers()
        self.wfile.write(payload)

    def _server(self) -> DelayedMcp:
        server = _DelayedMcpHandler.recording
        if server is None:
            raise RuntimeError("the delayed MCP server is missing")
        return server


async def await_call_cleanup(
    server: DelayedMcp, session: _native.NativeSession, request: str, entry: str
) -> None:
    pending = asyncio.create_task(async_mcp_call(session, mcp_request()))
    assert await asyncio.to_thread(server.tool_started.wait, DEFAULT_TIMEOUT)
    pending.cancel()
    with pytest.raises(asyncio.CancelledError):
        await pending
    assert await asyncio.to_thread(server.delete_started.wait, DEFAULT_TIMEOUT)
    # Keep the native session alive so Drop cannot satisfy the call's shutdown obligation.
    finish = (
        asyncio.to_thread(session.completion, request)
        if entry == "completion"
        else async_mcp_call(session, request)
    )
    finishing = asyncio.create_task(finish)
    try:
        done, _waiting = await asyncio.wait({finishing}, timeout=SHORT_TIMEOUT)
        assert not done
        assert not server.delete_finished.is_set()
    finally:
        server.delete_release.set()
        server.tool_release.set()
    try:
        answer = await finishing
        assert answer_text(response_text(answer)) == "done"
    finally:
        assert server.delete_finished.is_set()


@pytest.mark.parametrize("entry", ["completion", "acompletion"])
@pytest.mark.parametrize("fails", [False, True])
def test_call_waits_for_delete(entry: str, *, fails: bool) -> None:
    with DelayedMcp() as server, FakeOpenAi() as openai:
        session = mcp_session(server, openai)
        arguments: dict[str, JsonValue] = {
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "mock_response": "done",
        }
        wire: dict[str, JsonValue] = {"arguments": arguments}
        request = json.dumps(wire)
        if fails:
            with pytest.raises(_native.NativeError):
                asyncio.run(await_call_cleanup(server, session, "{}", entry))
        else:
            asyncio.run(await_call_cleanup(server, session, request, entry))
