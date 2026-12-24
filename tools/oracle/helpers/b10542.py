from collections.abc import Callable
from typing import Final, Protocol, TypedDict, runtime_checkable

import litellm
import litellm.litellm_core_utils.get_supported_openai_params as supported_params
from pydantic import ConfigDict, JsonValue, TypeAdapter

litellm.suppress_debug_info = True


@runtime_checkable
class SupportedParams(Protocol):
    get_supported_openai_params: Callable[
        [str, str | None, str, str | None], list[JsonValue] | None
    ]


SUPPORTED: Final[SupportedParams] = TypeAdapter[SupportedParams](
    SupportedParams, config=ConfigDict(arbitrary_types_allowed=True)
).validate_python(supported_params)


class Call(TypedDict):
    model: str
    custom_llm_provider: str | None
    base_model: str | None


class Input(TypedDict):
    calls: list[Call]


def run(input_value: Input) -> list[JsonValue]:
    return [
        SUPPORTED.get_supported_openai_params(
            call["model"],
            call["custom_llm_provider"],
            "chat_completion",
            call["base_model"],
        )
        for call in input_value["calls"]
    ]
