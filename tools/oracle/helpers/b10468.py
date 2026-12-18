import contextlib
import io
from decimal import Decimal
from typing import Final, Literal, TypedDict

import httpx
import litellm
from litellm.cost_calculator import response_cost_calculator  # pyright: ignore[reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/cost_calculator.py#L2020
from litellm.types.llms.openai import HttpxBinaryResponseContent, OpenAIModerationResponse
from litellm.types.utils import (
    ImageResponse,
    ModelResponse,
    RerankResponse,
    StandardBuiltInToolsParams,
    TranscriptionResponse,
    TranscriptionUsageTokensObject,
)
from pydantic import JsonValue, TypeAdapter

# get_llm_provider without a model prints a banner to stdout and breaks the JSON answer
litellm.suppress_debug_info = True

CallKind = Literal[
    "completion",
    "acompletion",
    "image_generation",
    "aimage_generation",
    "transcription",
    "atranscription",
    "speech",
    "aspeech",
    "rerank",
    "arerank",
    "moderation",
    "amoderation",
]


class Input(TypedDict):
    model_cost: dict[str, dict[str, JsonValue]]
    model: str
    call_type: CallKind
    answer: dict[str, JsonValue]
    cache_hit: bool | None
    custom_llm_provider: str | None
    base_model: str | None
    optional_params: dict[str, JsonValue]
    custom_pricing: bool
    prompt: str
    standard_built_in_tools_params: StandardBuiltInToolsParams | None
    router_model_id: str | None
    data_residency: str | None
    vertex_location: str | None
    region_name: str | None


class ChatAnswer(ModelResponse):
    def set_hidden(self, hidden: dict[str, JsonValue]) -> None:
        self._hidden_params = hidden


class ImageAnswer(ImageResponse):
    def set_hidden(self, hidden: dict[str, JsonValue]) -> None:
        self._hidden_params = hidden


class TranscribeAnswer(TranscriptionResponse):
    def set_hidden(self, hidden: dict[str, JsonValue]) -> None:
        self._hidden_params = hidden


class SpeechAnswer(HttpxBinaryResponseContent):
    def set_hidden(self, hidden: dict[str, JsonValue]) -> None:
        self._hidden_params = hidden


class RerankAnswer(RerankResponse):
    def set_hidden(self, hidden: dict[str, JsonValue]) -> None:
        self._hidden_params = hidden


class ModerationAnswer(OpenAIModerationResponse):
    def set_hidden(self, hidden: dict[str, JsonValue]) -> None:
        self._hidden_params = hidden


CHAT: Final[TypeAdapter[ChatAnswer]] = TypeAdapter(ChatAnswer)
IMAGE: Final[TypeAdapter[ImageAnswer]] = TypeAdapter(ImageAnswer)
RERANK: Final[TypeAdapter[RerankAnswer]] = TypeAdapter(RerankAnswer)
MODERATION: Final[TypeAdapter[ModerationAnswer]] = TypeAdapter(ModerationAnswer)
HIDDEN: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
FLOAT: Final[TypeAdapter[float]] = TypeAdapter(float)
TOKENS: Final[TypeAdapter[TranscriptionUsageTokensObject]] = TypeAdapter(
    TranscriptionUsageTokensObject
)
BYTES: Final[TypeAdapter[list[int]]] = TypeAdapter(list[int])
HEADERS: Final[TypeAdapter[dict[str, str]]] = TypeAdapter(dict[str, str])
STATUS: Final[TypeAdapter[int]] = TypeAdapter(int)


def hidden_of(answer: dict[str, JsonValue]) -> dict[str, JsonValue]:
    raw = answer.get("_hidden_params")
    if raw is None:
        return {}
    return HIDDEN.validate_python(raw)


def chat_answer(answer: dict[str, JsonValue]) -> ChatAnswer:
    response = CHAT.validate_python(
        {key: value for key, value in answer.items() if key != "_hidden_params"}
    )
    response.set_hidden(hidden_of(answer))
    return response


def image_answer(answer: dict[str, JsonValue]) -> ImageAnswer:
    response = IMAGE.validate_python(
        {key: value for key, value in answer.items() if key != "_hidden_params"}
    )
    response.set_hidden(hidden_of(answer))
    return response


def transcribe_answer(answer: dict[str, JsonValue]) -> TranscribeAnswer:
    response = TranscribeAnswer(text=TEXT.validate_python(answer["text"]))
    raw_usage = answer.get("usage")
    if raw_usage is not None:
        response.usage = TOKENS.validate_python(raw_usage)
    raw_duration = answer.get("duration")
    if raw_duration is not None:
        response["duration"] = FLOAT.validate_python(raw_duration)
    response.set_hidden(hidden_of(answer))
    return response


def speech_answer(answer: dict[str, JsonValue]) -> SpeechAnswer:
    status = STATUS.validate_python(answer["status"])
    content = BYTES.validate_python(answer["content"])
    headers = HEADERS.validate_python(answer["headers"])
    response = SpeechAnswer(
        httpx.Response(status_code=status, content=bytes(content), headers=headers)
    )
    response.set_hidden(hidden_of(answer))
    return response


def rerank_answer(answer: dict[str, JsonValue]) -> RerankAnswer:
    response = RERANK.validate_python(
        {key: value for key, value in answer.items() if key != "_hidden_params"}
    )
    response.set_hidden(hidden_of(answer))
    return response


def moderation_answer(answer: dict[str, JsonValue]) -> ModerationAnswer:
    response = MODERATION.validate_python(
        {key: value for key, value in answer.items() if key != "_hidden_params"}
    )
    response.set_hidden(hidden_of(answer))
    return response


def answer_object(
    call_type: CallKind, answer: dict[str, JsonValue]
) -> ChatAnswer | ImageAnswer | TranscribeAnswer | SpeechAnswer | RerankAnswer | ModerationAnswer:
    if call_type in ("completion", "acompletion"):
        return chat_answer(answer)
    if call_type in ("image_generation", "aimage_generation"):
        return image_answer(answer)
    if call_type in ("transcription", "atranscription"):
        return transcribe_answer(answer)
    if call_type in ("speech", "aspeech"):
        return speech_answer(answer)
    if call_type in ("rerank", "arerank"):
        return rerank_answer(answer)
    if call_type in ("moderation", "amoderation"):
        return moderation_answer(answer)
    raise ValueError(f"unknown call type {call_type}")


def run(input_value: Input) -> dict[str, str]:
    entries: dict[str, dict[str, JsonValue]] = {
        name: dict(fields) for name, fields in input_value["model_cost"].items()
    }
    litellm.model_cost = entries
    answer = answer_object(input_value["call_type"], input_value["answer"])
    with contextlib.redirect_stdout(io.StringIO()):
        cost = response_cost_calculator(
            response_object=answer,
            model=input_value["model"],
            custom_llm_provider=input_value["custom_llm_provider"],
            call_type=input_value["call_type"],
            optional_params=input_value["optional_params"],
            cache_hit=input_value["cache_hit"],
            base_model=input_value["base_model"],
            custom_pricing=input_value["custom_pricing"],
            prompt=input_value["prompt"],
            standard_built_in_tools_params=input_value["standard_built_in_tools_params"],
            litellm_model_name=None,
            router_model_id=input_value["router_model_id"],
            litellm_logging_obj=None,
            data_residency=input_value["data_residency"],
            vertex_location=input_value["vertex_location"],
            region_name=input_value["region_name"],
        )
    return {"cost": format(Decimal(repr(cost)).normalize(), "f")}
