from datetime import UTC, datetime
from typing import Final, Literal, Protocol

from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.types.utils import EmbeddingResponse, ModelResponse, StandardLoggingPayload
from pydantic import BaseModel, JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

NOW: Final = datetime(2024, 1, 1, tzinfo=UTC)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Input(TypedDict):
    kind: Literal["chat", "embeddings", "dict"]
    hidden_params: dict[str, JsonValue] | None
    cache_hit: bool | None
    existing_cost: JsonValue
    response_headers: JsonValue
    metadata: dict[str, JsonValue] | None
    calculator_cost: float | None


class Details(Protocol):
    model_call_details: dict[str, JsonValue]


class MetadataView(BaseModel):
    hidden_params: JsonValue = None


class ParamsView(BaseModel):
    metadata: MetadataView | None = None


class Answer(BaseModel):
    response_cost: JsonValue = None
    response_headers: JsonValue = None
    hidden_params: JsonValue = None
    calculator_calls: int


PARAMS: Final[TypeAdapter[ParamsView]] = TypeAdapter(ParamsView)


class Subject(Logging):
    calculator_cost: float | None = None
    calculator_calls: int = 0

    @override
    def _build_standard_logging_payload(  # ast-grep-ignore: no-long-names
        self,
        init_response_obj: object,  # ast-grep-ignore: no-loose-types
        start_time: datetime,
        end_time: datetime,
    ) -> StandardLoggingPayload | None:
        del init_response_obj, start_time, end_time
        return None

    @override
    def _response_cost_calculator(
        self,
        result: object,  # ast-grep-ignore: no-loose-types
        cache_hit: bool | None = None,
        litellm_model_name: str | None = None,
        router_model_id: str | None = None,
    ) -> float | None:
        del result, cache_hit, litellm_model_name, router_model_id
        self.calculator_calls += 1
        return self.calculator_cost


def result_of(input_value: Input) -> ModelResponse | EmbeddingResponse | dict[str, JsonValue]:
    raw_hidden = input_value["hidden_params"]
    hidden: dict[str, JsonValue] = {} if raw_hidden is None else raw_hidden
    response: ModelResponse | EmbeddingResponse
    if input_value["kind"] == "chat":
        response = ModelResponse(model="gpt-4o")
    elif input_value["kind"] == "embeddings":
        response = EmbeddingResponse(model="text-embedding-3-small")
    else:
        body: dict[str, JsonValue] = {
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "gpt-4o",
        }
        return body
    response._hidden_params = hidden  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/utils.py#L2088
    return response


def collected(details: Details, calls: int) -> JsonValue:
    params = PARAMS.validate_python(details.model_call_details["litellm_params"])
    metadata = params.metadata
    hidden: JsonValue = None
    if metadata is not None:
        hidden = metadata.hidden_params
    answer = Answer(
        response_cost=details.model_call_details.get("response_cost"),
        response_headers=details.model_call_details.get("response_headers"),
        hidden_params=hidden,
        calculator_calls=calls,
    )
    return JSON.validate_json(answer.model_dump_json())


def run(input_value: Input) -> JsonValue:
    messages: list[JsonValue] = []
    subject = Subject(
        model="gpt-4o",
        messages=messages,
        stream=False,
        call_type="completion",
        start_time=NOW,
        litellm_call_id="call-1",
        function_id="function-1",
    )
    subject.calculator_cost = input_value["calculator_cost"]
    subject.calculator_calls = 0
    details: Details = subject
    metadata: JsonValue = input_value["metadata"]
    params: dict[str, JsonValue] = {"metadata": metadata}
    details.model_call_details["litellm_params"] = params
    details.model_call_details["response_cost"] = input_value["existing_cost"]
    details.model_call_details["response_headers"] = input_value["response_headers"]
    result = result_of(input_value)
    subject.success_handler(
        result=result,
        start_time=NOW,
        end_time=NOW,
        cache_hit=input_value["cache_hit"],
    )
    return collected(details, subject.calculator_calls)
