import asyncio
import logging
import os
import sys
from typing import Final, Literal

import litellm
from litellm.proxy._experimental.mcp_server.mcp_server_manager import global_mcp_server_manager
from litellm.responses.mcp.chat_completions_handler import acompletion_with_mcp  # pyright: ignore[reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/chat_completions_handler.py#L85-L90
from litellm.responses.mcp.litellm_proxy_mcp_handler import LiteLLM_Proxy_MCP_Handler
from litellm.types.utils import ModelResponse
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict

from b10122 import answer as approval_answer
from responses_mcp_discovery import (
    HEADER_ENV,
    PROXY_MODULE,
    AllowedIds,
    Listing,
    ListingCall,
    ProxyModule,
    Recorder,
    ScriptedCache,
    diagnostics,
    patch_gateway,
    tools_of,
)


class PlanInput(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]]
    tools: list[dict[str, JsonValue]] | None
    stream: bool
    request: dict[str, JsonValue]
    mock_tool_calls: list[dict[str, JsonValue]] | None
    parameters: dict[str, JsonValue]


class Input(TypedDict):
    plan: PlanInput
    fetched_tools: list[dict[str, JsonValue]]


class MessageView(TypedDict, total=False):
    provider_specific_fields: dict[str, JsonValue]


class ChoiceView(TypedDict):
    message: MessageView


class ReplyView(TypedDict):
    choices: list[ChoiceView]


class Decision(TypedDict):
    mode: Literal["direct", "metadata", "execute"]
    follow_up: bool


class Answer(Decision):
    initial: dict[str, JsonValue]
    forwarded: dict[str, JsonValue]
    provider_fields: list[dict[str, JsonValue] | None]
    listing_calls: list[ListingCall]
    diagnostics: list[JsonValue]


JSON: Final = TypeAdapter(JsonValue)
REPLY: Final = TypeAdapter(ReplyView)
FLAG: Final = TypeAdapter(bool)


class Completion:
    def __init__(self) -> None:
        self.arguments: dict[str, JsonValue] = {}
        choices: list[dict[str, JsonValue]] = [
            {
                "message": {
                    "role": "assistant",
                    "content": "ok",
                    "provider_specific_fields": {"existing": "kept"},
                },
            },
        ]
        self.response = ModelResponse(
            id="chatcmpl-plan",
            created=1,
            model="model",
            choices=choices,
        )

    async def __call__(self, **kwargs: JsonValue) -> ModelResponse:
        self.arguments = kwargs
        return self.response


async def decision(tools: list[dict[str, JsonValue]] | None) -> Decision:
    items: list[dict[str, JsonValue]] = [] if tools is None else tools
    routes = await LiteLLM_Proxy_MCP_Handler.routes_through_gateway(items)
    gateway = [tool for tool, routed in zip(items, routes, strict=True) if routed]
    automatic = FLAG.validate_python(
        approval_answer({"function": "should_auto_execute_tools", "references": gateway}),
    )
    return {
        "mode": "execute" if automatic else ("metadata" if gateway else "direct"),
        "follow_up": automatic,
    }


async def compute(
    input_value: Input,
    completion: Completion,
    listing: Listing,
    recorder: Recorder,
) -> JsonValue:
    plan = input_value["plan"]
    kwargs = dict(plan["parameters"])
    kwargs.update(plan["request"])
    kwargs["stream"] = plan["stream"]
    if plan["mock_tool_calls"] is not None:
        kwargs["mock_tool_calls"] = JSON.validate_python(plan["mock_tool_calls"])
    await acompletion_with_mcp(
        plan["model"],
        plan["messages"],
        plan["tools"],
        **kwargs,
    )
    reply = REPLY.validate_json(completion.response.model_dump_json())
    arguments = dict(completion.arguments)
    forwarded = {key: arguments.pop(key) for key in plan["request"] if key in arguments}
    branch = await decision(plan["tools"])
    answer: Answer = {
        "mode": branch["mode"],
        "follow_up": branch["follow_up"],
        "initial": arguments,
        "forwarded": forwarded,
        "provider_fields": [
            choice["message"].get("provider_specific_fields") for choice in reply["choices"]
        ],
        "listing_calls": listing.calls,
        "diagnostics": diagnostics(recorder),
    }
    return JSON.validate_python(answer)


def run(input_value: Input) -> JsonValue:
    os.environ[HEADER_ENV] = "x-mcp-auth"
    global_mcp_server_manager.config_mcp_servers = {}
    global_mcp_server_manager.registry = {}
    sys.modules[PROXY_MODULE] = ProxyModule(ScriptedCache({}), database=False)
    listing = Listing(tools_of(input_value["fetched_tools"]))
    patch_gateway(listing, AllowedIds([]))
    recorder = Recorder()
    logger = logging.getLogger("LiteLLM")
    logger.handlers = [recorder]
    logger.setLevel(logging.DEBUG)
    completion = Completion()
    litellm.acompletion = completion
    return asyncio.run(compute(input_value, completion, listing, recorder))
