import asyncio
import logging
from collections.abc import AsyncIterator, Iterator, Mapping
from typing import Final, NotRequired, TypedDict, TypeVar, cast

import litellm
from litellm.llms.anthropic.pass_through.messages.mcp_handler import anthropic_messages_with_mcp
from litellm.proxy._experimental.mcp_server import mcp_server_manager
from litellm.proxy._experimental.mcp_server import server as gateway_server
from litellm.proxy._experimental.mcp_server.faults.list_outcomes import AggregateToolListing
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import CallToolResult
from mcp.types import Tool as MCPTool
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

LOGGER_NAME: Final = "LiteLLM"
CAP_PREFIX: Final = "MCP tool loop hit its "
ORACLE_CALL_ID: Final = "oracle-call"

# The manager accepts arbitrary argument values; validate them before recording effects.
Argument = TypeVar("Argument")

JSON: Final = TypeAdapter(JsonValue)
SCHEMA: Final = TypeAdapter(dict[str, JsonValue])
TEXT: Final = TypeAdapter(str)
OPTIONAL_TEXT: Final = TypeAdapter(str | None)
ARGUMENTS: Final = TypeAdapter(dict[str, JsonValue])
TOOL_RESULT: Final = TypeAdapter(CallToolResult)


class CallInput(TypedDict):
    model: str
    max_tokens: int
    messages: list[dict[str, JsonValue]]
    tools: NotRequired[list[dict[str, JsonValue]] | None]
    stream: NotRequired[bool]
    temperature: NotRequired[float | None]


class Input(TypedDict):
    call: CallInput
    replies: list[dict[str, JsonValue]]
    response: dict[str, JsonValue]
    servers: NotRequired[list[dict[str, JsonValue]]]
    allowed_server_ids: NotRequired[list[str]]
    fetched_tools: NotRequired[list[dict[str, JsonValue]]]
    container: NotRequired[JsonValue]


class CallView(TypedDict):
    model: str
    max_tokens: int
    messages: list[dict[str, JsonValue]]
    tools: list[dict[str, JsonValue]] | None
    stream: bool | None
    temperature: float | None
    metadata: JsonValue
    stop_sequences: JsonValue
    system: JsonValue
    thinking: JsonValue
    tool_choice: JsonValue
    top_k: JsonValue
    top_p: JsonValue
    container: JsonValue
    _skip_mcp_handler: JsonValue


class Effect(TypedDict):
    server_name: str
    name: str
    arguments: dict[str, JsonValue]


class Diagnostic(TypedDict):
    level: str
    message: str


class Output(TypedDict):
    response: JsonValue
    calls: list[CallView]
    effects: list[Effect]
    diagnostics: list[Diagnostic]


class Recorder(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.messages: list[dict[str, str]] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append({"level": record.levelname.lower(), "message": record.getMessage()})


class MessagesCall:
    def __init__(self, replies: list[dict[str, JsonValue]]) -> None:
        self._replies = list(replies)
        self.calls: list[CallView] = []

    async def __call__(self, **kwargs: object) -> dict[str, JsonValue]:
        self.calls.append(call_view(kwargs))
        return self._replies.pop(0)


class AllowedIds:
    def __init__(self, ids: list[str]) -> None:
        self._ids = ids

    async def __call__(self, _user_api_key_auth: UserAPIKeyAuth | None = None) -> list[str]:
        return self._ids


class Listing:
    def __init__(self, tools: list[MCPTool]) -> None:
        self._tools = tools

    async def __call__(self, **_kwargs: object) -> AggregateToolListing:
        return AggregateToolListing(tools=self._tools, outcomes={})


class Script(MCPServerManager):
    def __init__(self, spec: Input, servers: list[MCPServer]) -> None:
        super().__init__()
        self.spec: Final = spec
        self.effects: list[Effect] = []
        self.config_mcp_servers = {server.server_id: server for server in servers}
        self.registry = {}
        allowed = spec.get("allowed_server_ids")
        object.__setattr__(
            self, "get_allowed_mcp_servers", AllowedIds([] if allowed is None else allowed)
        )

    @override
    async def call_tool(
        self,
        server_name: str,
        name: str,
        arguments: dict[str, Argument],
        *_args: Argument,
        **_kwargs: Argument,
    ) -> CallToolResult:
        self.effects.append(
            Effect(
                server_name=server_name,
                name=name,
                arguments=ARGUMENTS.validate_python(arguments),
            ),
        )
        return TOOL_RESULT.validate_python(self.spec["response"])


def call_view(kwargs: Mapping[str, object]) -> CallView:
    padded: dict[str, object] = {
        "model": kwargs.get("model"),
        "max_tokens": kwargs.get("max_tokens"),
        "messages": kwargs["messages"],
        "tools": kwargs.get("tools"),
        "stream": kwargs.get("stream"),
        "temperature": kwargs.get("temperature"),
        "metadata": kwargs.get("metadata"),
        "stop_sequences": kwargs.get("stop_sequences"),
        "system": kwargs.get("system"),
        "thinking": kwargs.get("thinking"),
        "tool_choice": kwargs.get("tool_choice"),
        "top_k": kwargs.get("top_k"),
        "top_p": kwargs.get("top_p"),
        "container": kwargs.get("container"),
        "_skip_mcp_handler": kwargs.get("_skip_mcp_handler"),
    }
    return TypeAdapter(CallView).validate_python(padded)


def tools_of(values: list[dict[str, JsonValue]]) -> list[MCPTool]:
    tools: list[MCPTool] = []
    for value in values:
        description = OPTIONAL_TEXT.validate_python(value.get("description"))
        schema = SCHEMA.validate_python(value["inputSchema"])
        name = TEXT.validate_python(value["name"])
        tools.append(MCPTool(name=name, description=description, input_schema=schema))
    return tools


def diagnostics(recorder: Recorder) -> list[Diagnostic]:
    found: list[Diagnostic] = []
    for message in recorder.messages:
        if message["message"].startswith(CAP_PREFIX):
            found.append(Diagnostic(level=message["level"], message=message["message"]))
    return found


def exchange_manager(manager: MCPServerManager) -> MCPServerManager:
    previous = mcp_server_manager.global_mcp_server_manager
    mcp_server_manager.global_mcp_server_manager = manager  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L7433
    return previous


async def compute(
    input_value: Input, script: Script, call: MessagesCall, recorder: Recorder
) -> Output:
    spec = input_value["call"]
    result = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/mcp_handler.py#L64-L70
        object,
        await anthropic_messages_with_mcp(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/mcp_handler.py#L64-L70
            max_tokens=spec["max_tokens"],
            messages=spec["messages"],
            model=spec["model"],
            tools=spec.get("tools"),
            stream=spec.get("stream"),
            temperature=spec.get("temperature"),
            container=input_value.get("container"),
            litellm_call_id=ORACLE_CALL_ID,
        ),
    )
    if isinstance(result, (Iterator, AsyncIterator)):
        raise TypeError("the oracle never scripts a streaming messages response")
    return Output(
        response=JSON.validate_python(result),
        calls=call.calls,
        effects=script.effects,
        diagnostics=diagnostics(recorder),
    )


def run(input_value: Input) -> Output:
    server_values = input_value.get("servers")
    servers: list[MCPServer] = []
    if server_values is not None:
        servers = [MCPServer.model_validate(value) for value in server_values]  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/mcp_server/mcp_server_manager.py#L88
    script = Script(input_value, servers)
    call = MessagesCall(input_value["replies"])
    previous_manager = exchange_manager(script)
    previous_messages: Final = cast(object, litellm.anthropic_messages)  # pyright: ignore[reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L2342
    object.__setattr__(litellm, "anthropic_messages", call)
    fetched = input_value.get("fetched_tools")
    tools = [] if fetched is None else tools_of(fetched)
    object.__setattr__(gateway_server, "_get_tools_from_mcp_servers", Listing(tools))
    recorder = Recorder()
    logger = logging.getLogger(LOGGER_NAME)
    saved_handlers = logger.handlers
    saved_level = logger.level
    logger.handlers = [recorder]
    logger.setLevel(logging.DEBUG)
    try:
        return asyncio.run(compute(input_value, script, call, recorder))
    finally:
        logger.handlers = saved_handlers
        logger.setLevel(saved_level)
        object.__setattr__(litellm, "anthropic_messages", previous_messages)
        exchange_manager(previous_manager)
