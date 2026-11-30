from typing import Literal, TypeAlias, TypedDict

import httpx
import litellm
from litellm.proxy.pass_through_endpoints.llm_passthrough_endpoints import (
    is_passthrough_request_streaming,
)
from litellm.proxy.pass_through_endpoints.pass_through_endpoints import (
    HttpPassThroughEndpointHelpers,
)
from pydantic import JsonValue


class StreamingBodyInput(TypedDict):
    function: Literal["streaming_body"]
    body: JsonValue


class TargetUrlInput(TypedDict):
    function: Literal["target_url"]
    base: str
    endpoint: str


Input: TypeAlias = StreamingBodyInput | TargetUrlInput


# The factory route's block: the endpoint path as httpx reads it, joined to the base path.
def target_url(base: str, endpoint: str) -> str:
    encoded_endpoint = httpx.URL(endpoint).path
    if not encoded_endpoint.startswith("/"):
        encoded_endpoint = "/" + encoded_endpoint
    base_url = httpx.URL(base)
    updated_url = base_url.copy_with(
        path=HttpPassThroughEndpointHelpers.join_base_and_endpoint_path(
            base_url, encoded_endpoint
        )
    )
    return str(updated_url)


def run(input_value: Input) -> JsonValue:
    litellm.suppress_debug_info = True
    answer: JsonValue = None
    match input_value["function"]:
        case "streaming_body":
            answer = {"result": is_passthrough_request_streaming(input_value["body"])}
        case "target_url":
            answer = {"result": target_url(input_value["base"], input_value["endpoint"])}
    return answer
