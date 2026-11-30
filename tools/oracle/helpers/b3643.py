from datetime import datetime
from typing import Final, Protocol, TypedDict, Unpack, runtime_checkable

from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    vertex_ai_live_passthrough_logging_handler as live_handler,
)
from litellm.types.utils import Usage
from pydantic import ConfigDict, JsonValue, TypeAdapter

START: Final = datetime.fromisoformat("2026-01-01T00:00:00+00:00")
ARBITRARY: Final = ConfigDict(arbitrary_types_allowed=True)
MODEL: Final = "b3643-live-model"


class Input(TypedDict):
    websocket_messages: list[JsonValue]


class HandlerCall(TypedDict):
    websocket_messages: list[JsonValue]
    logging_obj: Logging
    url_route: str
    start_time: datetime
    end_time: datetime
    request_body: dict[str, JsonValue]
    model: str


class LiveResponse(Protocol):
    usage: Usage


class HandlerAnswer(TypedDict):
    result: LiveResponse | None


@runtime_checkable
class LiveHandler(Protocol):
    def vertex_ai_live_passthrough_handler(  # ast-grep-ignore: no-long-names
        self, **kwargs: Unpack[HandlerCall]
    ) -> HandlerAnswer: ...


INPUT: Final = TypeAdapter(Input)
JSON: Final = TypeAdapter(dict[str, JsonValue])
HANDLER: Final = TypeAdapter(LiveHandler, config=ARBITRARY)


def run(input_value: Input) -> dict[str, JsonValue]:
    case = INPUT.validate_python(input_value)
    logging_obj = Logging(
        model="",
        messages=None,
        stream=False,
        call_type="pass_through_endpoint",
        start_time=START,
        litellm_call_id="b3643-call",
        function_id="b3643",
    )
    handler = HANDLER.validate_python(live_handler.VertexAILivePassthroughLoggingHandler())
    answer = handler.vertex_ai_live_passthrough_handler(
        websocket_messages=case["websocket_messages"],
        logging_obj=logging_obj,
        url_route="/vertex_ai/live",
        start_time=START,
        end_time=START,
        request_body={},
        model=MODEL,
    )
    response = answer["result"]
    usage = None if response is None else JSON.validate_json(response.usage.model_dump_json())
    return {"usage": usage}
