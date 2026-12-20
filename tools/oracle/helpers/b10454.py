import json
from typing import TypedDict, cast

from litellm.responses.litellm_completion_transformation.transformation import (
    TOOL_CALLS_CACHE,
)
from litellm.responses.litellm_completion_transformation.transformation import (
    LiteLLMCompletionResponsesConfig as ResponsesConfig,
)
from openai.types.responses.response_input_param import ResponseInputParam
from pydantic import JsonValue, TypeAdapter

WIRE = TypeAdapter(JsonValue)
ITEMS: TypeAdapter[ResponseInputParam] = TypeAdapter(ResponseInputParam)


class Request(TypedDict, total=False):
    model: str
    instructions: str


class CallSeed(TypedDict):
    id: str
    name: str
    arguments: str


class Input(TypedDict):
    request: Request
    items: ResponseInputParam
    tools: list[dict[str, JsonValue]]
    calls: list[CallSeed]


def run(input_value: Input) -> JsonValue:
    for call in input_value["calls"]:
        definition: JsonValue = {
            "id": call["id"],
            "type": "function",
            "function": {"name": call["name"], "arguments": call["arguments"]},
        }
        TOOL_CALLS_CACHE.set_cache(call["id"], definition)  # type: ignore[no-untyped-call]  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/caching/in_memory_cache.py#L158
    request = input_value["request"]
    params: dict[str, JsonValue] = {}
    if "model" in request:
        params["model"] = request["model"]
    if "instructions" in request:
        params["instructions"] = request["instructions"]
    items = ITEMS.validate_python(input_value["items"])
    messages = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/litellm_completion_transformation/transformation.py#L487-L532
        JsonValue,
        ResponsesConfig.transform_responses_api_input_to_messages(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/litellm_completion_transformation/transformation.py#L487-L532
            input=items,
            responses_api_request=params,
            replay_reasoning=False,
        ),
    )
    chat_tools, _ = (
        ResponsesConfig.transform_responses_api_tools_to_chat_completion_tools(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/litellm_completion_transformation/transformation.py#L2042
            input_value["tools"]
        )
    )
    output = {  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/litellm_completion_transformation/transformation.py#L2042
        "messages": messages,
        "tools": chat_tools,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/litellm_completion_transformation/transformation.py#L2042
    }
    return WIRE.validate_json(json.dumps(output))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/litellm_completion_transformation/transformation.py#L2042
