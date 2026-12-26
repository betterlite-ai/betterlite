from datetime import UTC, datetime
from typing import Final, Literal, NotRequired, Protocol, cast, runtime_checkable

import httpx
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.types.agents import LiteLLMSendMessageResponse
from litellm.types.interactions.generated import (
    InteractionsAPIStreamingResponse as InteractionChunk,
)
from litellm.types.llms.openai import (
    ResponseCompletedEvent,
    ResponseFailedEvent,
    ResponseIncompleteEvent,
    ResponsesAPIResponse,
)
from litellm.types.utils import ModelResponse
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter, ValidationError
from typing_extensions import TypedDict

NOW: Final = datetime(2026, 1, 1, tzinfo=UTC)
CHAT: Final[TypeAdapter[ModelResponse]] = TypeAdapter(ModelResponse)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Upstream(TypedDict):
    status_code: int
    headers: dict[str, str]
    body: str


class Input(TypedDict):
    step: Literal["assemble", "logged_result"]
    stream: bool | None
    call_type: str
    result: JsonValue
    result_kind: NotRequired[Literal["chat", "other"]]
    optional_params: NotRequired[dict[str, JsonValue]]
    httpx_response: NotRequired[Upstream | None]
    streamed_anthropic_message_id: NotRequired[str | None]
    call_details_usage: NotRequired[dict[str, JsonValue] | None]


class Shape(TypedDict, total=False):
    type: str
    object: str | None


SHAPE: Final[TypeAdapter[Shape]] = TypeAdapter(Shape)
EVENTS: Final[dict[str, type[BaseModel]]] = {
    "response.completed": ResponseCompletedEvent,
    "response.incomplete": ResponseIncompleteEvent,
    "response.failed": ResponseFailedEvent,
}


class Hidden(BaseModel):
    model_config = ConfigDict(from_attributes=True)

    params: dict[str, JsonValue] = Field(alias="_hidden_params")


class Details(Protocol):
    model_call_details: dict[str, JsonValue | httpx.Response]


@runtime_checkable
class Dumpable(Protocol):
    def model_dump(self, *, mode: Literal["json"]) -> dict[str, JsonValue]: ...


class Success(Protocol):
    def __call__(
        self,
        *,
        result: BaseModel | JsonValue,
        start_time: datetime,
        end_time: datetime,
        standard_logging_object: dict[str, JsonValue],
    ) -> tuple[datetime, datetime, BaseModel | JsonValue]: ...


def result_for(case: Input) -> BaseModel | JsonValue:
    raw = case["result"]
    if case.get("result_kind") == "chat":
        return CHAT.validate_python(raw)
    try:
        shape = SHAPE.validate_python(raw)
    except ValidationError:
        return raw
    kind = shape.get("type")
    model: type[BaseModel]
    if kind is not None and kind in EVENTS:
        model = EVENTS[kind]
    elif shape.get("object") == "response":
        model = ResponsesAPIResponse
    elif case["call_type"] in {"create_interaction", "acreate_interaction", "create", "acreate"}:
        model = InteractionChunk
    elif case["call_type"] in {"asend_message", "send_message"}:
        model = LiteLLMSendMessageResponse
    else:
        return raw
    return model.model_validate(raw)


def rendered(result: Dumpable | JsonValue) -> JsonValue:
    match result:
        case Dumpable():
            return {
                "response": JSON.validate_python(result.model_dump(mode="json")),
                "hidden_params": Hidden.model_validate(result).params,
            }
        case str() | bool() | int() | float() | list() | dict() | None:
            return {"response": result, "hidden_params": {}}


class Subject(Logging):
    def probe(self, case: Input) -> JsonValue:
        result = result_for(case)
        if case["step"] == "assemble":
            complete = self._get_assembled_streaming_response(
                result, NOW, NOW, is_async=True, streaming_chunks=[]
            )
            return None if complete is None else rendered(complete)
        success = cast("Success", self._success_handler_helper_fn)  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/litellm_logging.py#L2497-L2505
        try:
            _, _, converted = success(
                result=result, start_time=NOW, end_time=NOW, standard_logging_object={}
            )
        except Exception as error:
            if str(error).startswith("[Non-Blocking] LiteLLM.Success_Call Error:"):
                return {"failed": True}
            raise
        return rendered(converted)


def run(input_value: Input) -> JsonValue:
    messages: list[JsonValue] = []
    subject = Subject(
        model="oracle-model",
        messages=messages,
        stream=input_value["stream"],
        call_type=input_value["call_type"],
        start_time=NOW,
        litellm_call_id="oracle",
        function_id="oracle",
    )
    params: dict[str, JsonValue] = {}
    if "optional_params" in input_value:
        params = input_value["optional_params"]
    subject.optional_params = params
    details: Details = subject
    upstream = input_value.get("httpx_response")
    if upstream is not None:
        details.model_call_details["httpx_response"] = httpx.Response(
            upstream["status_code"], headers=upstream["headers"], content=upstream["body"]
        )
    message_id = input_value.get("streamed_anthropic_message_id")
    if message_id is not None:
        subject.record_streamed_anthropic_message_id(message_id)
    if "call_details_usage" in input_value:
        details.model_call_details["usage"] = input_value["call_details_usage"]
    return subject.probe(input_value)
