from collections.abc import Awaitable, Mapping
from typing import Annotated, Final, Literal, Protocol, TypeAlias, runtime_checkable

from httpx2 import Headers
from pydantic import BaseModel, Field, JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict, override

from betterlite._completion import CustomStreamWrapper
from betterlite._completion.completion import completion_from_arguments, settle_outcome
from betterlite._completion.errors import ErrorPayload, _build_error
from betterlite._completion.stream import CompletionOutcome, usage_from_wire
from betterlite._completion.wire import WireUsage
from betterlite._cost.objects import hidden_params
from betterlite._endpoints import (
    CallPayload,
    CallValue,
    acall_native,
    call_native,
    model_from_arguments,
    read_settings,
    to_call_payload,
)
from betterlite._native import NativeTextError, NativeTextSession
from betterlite._text.stream import ChunkList, TextCompletionStreamWrapper
from betterlite.types.utils import ModelResponse, TextChoices, TextCompletionResponse
from betterlite.types.utils.text_completion import HiddenParams

SETTINGS: Final[tuple[str, ...]] = ("api_base", "api_key", "openai_key", "drop_params")
NAMED_ARGUMENTS: Final[tuple[str, ...]] = (
    "prompt", "model", "best_of", "echo", "frequency_penalty", "logit_bias", "logprobs",
    "max_tokens", "n", "presence_penalty", "stop", "stream", "stream_options", "suffix",
    "temperature", "top_p", "user", "api_base", "api_version", "api_key", "model_list",
    "custom_llm_provider",
)
SKIPPED_KWARGS: Final[tuple[str, ...]] = (
    "acompletion", "client", "litellm_logging_obj", "logger_fn",
    "model_list", "prompt", "shared_session", "text_completion",
)
CHAT_AWAITABLE: Final = "the chat fallback answered an awaitable to a synchronous call"

TEXT: Final[TypeAdapter[str | None]] = TypeAdapter(str | None)
OPTIONS: Final[TypeAdapter[dict[str, JsonValue] | None]] = TypeAdapter(dict[str, JsonValue] | None)

class TextChoiceWire(TypedDict):
    index: int
    text: NotRequired[str | None]
    finish_reason: NotRequired[str | None]
    logprobs: NotRequired[JsonValue]

class TextResponseWire(TypedDict):
    id: str
    created: int
    model: NotRequired[str | None]
    choices: list[TextChoiceWire]
    usage: NotRequired[WireUsage | None]

class TextWire(BaseModel):
    kind: Literal["text"]
    response: TextResponseWire

class ChatWire(BaseModel):
    kind: Literal["chat"]
    messages: list[JsonValue]

class StreamPayload(ErrorPayload):
    provider_headers: NotRequired[list[tuple[str, str]]]

class ChunksWire(BaseModel):
    kind: Literal["chunks"]
    chunks: list[str]
    model: str | None = None
    provider: str | None = None
    error: StreamPayload | None = None

@runtime_checkable
class StreamError(Protocol):
    model: str | None
    @override
    def __setattr__(self, name: str, value: CallValue) -> None: ...

class FailedChunks(ChunkList):
    error: BaseException | None = None

    @override
    def next_chunk(self) -> str | None:
        chunk = super().next_chunk()
        if chunk is not None or self.error is None:
            return chunk
        error, self.error = self.error, None
        raise error

AnswerKind: TypeAlias = Annotated[TextWire | ChatWire | ChunksWire, Field(discriminator="kind")]
ANSWER: Final[TypeAdapter[AnswerKind]] = TypeAdapter(AnswerKind)


def text_completion(
    prompt: JsonValue, model: str | None = None, best_of: int | None = None,
    echo: bool | None = None, frequency_penalty: float | None = None,
    logit_bias: JsonValue = None,
    logprobs: int | None = None, max_tokens: int | None = None, n: int | None = None,
    presence_penalty: float | None = None,
    stop: JsonValue = None,
    stream: bool | None = None,
    stream_options: JsonValue = None,
    suffix: str | None = None,
    temperature: float | None = None,
    top_p: float | None = None,
    user: str | None = None,
    api_base: str | None = None,
    api_version: str | None = None,
    api_key: str | None = None,
    model_list: JsonValue = None,
    custom_llm_provider: str | None = None,
    *args: JsonValue,
    **kwargs: CallValue,
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    # main.py reads engine as the model when the caller passed no model
    engine = TEXT.validate_python(kwargs.pop("engine", None))
    if engine is not None and model is None:
        model = engine
    named: dict[str, CallValue] = {
        "prompt": prompt, "model": model, "best_of": best_of, "echo": echo,
        "frequency_penalty": frequency_penalty, "logit_bias": logit_bias,
        "logprobs": logprobs, "max_tokens": max_tokens, "n": n,
        "presence_penalty": presence_penalty, "stop": stop, "stream": stream,
        "stream_options": stream_options, "suffix": suffix, "temperature": temperature,
        "top_p": top_p, "user": user, "api_base": api_base, "api_version": api_version,
        "api_key": api_key, "model_list": model_list, "custom_llm_provider": custom_llm_provider,
    }
    _ = args
    values: dict[str, CallValue] = {**kwargs, **named}
    answer = call_native(
        NativeTextSession("{}").text_completion, text_payload(values), NativeTextError
    )
    return sync_answer(answer, values)


async def atext_completion(
    *args: JsonValue, **kwargs: CallValue
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    # main.py reads the model before it awaits, so a call with no model raises at the call
    _ = model_from_arguments(args, kwargs)
    positional = dict(zip(NAMED_ARGUMENTS, args, strict=False))
    values: dict[str, CallValue] = {**kwargs, **positional}
    outer = TEXT.validate_python(values.get("model"))
    # main.py hands engine to text_completion, which reads it as the model when none was given
    engine = TEXT.validate_python(values.pop("engine", None))
    if engine is not None and values.get("model") is None:
        values["model"] = engine
    payload = text_payload(values, acompletion=True)
    answer = await acall_native(NativeTextSession("{}").atext_completion, payload, NativeTextError)
    return await async_answer(answer, values, outer)


def text_payload(values: Mapping[str, CallValue], *, acompletion: bool = False) -> CallPayload:
    arguments = passing_arguments(values)
    arguments["acompletion"] = acompletion
    # a missing prompt travels as null, the value main.py's dispatch refuses
    arguments["prompt"] = values.get("prompt")
    payload: dict[str, CallValue] = {"arguments": arguments, "settings": read_settings(SETTINGS)}
    # the top-level names are the payload's own: it drops the logger, refuses a client and warns
    payload["client"] = values.get("client")
    payload["logger_fn"] = values.get("logger_fn")
    payload["shared_session"] = values.get("shared_session")
    return to_call_payload(payload)


def passing_arguments(values: Mapping[str, CallValue]) -> dict[str, CallValue]:
    return {
        name: value
        for name, value in values.items()
        if value is not None and name not in SKIPPED_KWARGS
    }


def chat_arguments(
    values: Mapping[str, CallValue], messages: list[JsonValue]
) -> dict[str, CallValue]:
    arguments = passing_arguments(values)
    arguments["messages"] = messages
    return arguments


def sync_answer(
    answer: JsonValue, values: Mapping[str, CallValue]
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    match ANSWER.validate_python(answer):
        case ChatWire(messages=messages):
            outcome = completion_from_arguments(chat_arguments(values, messages))
            return sync_outcome(outcome, values)
        case TextWire(response=response):
            return buffered_text(response)
        case ChunksWire(chunks=chunks, model=None):
            return text_stream(CustomStreamWrapper(ChunkList(chunks)), values)
        case ChunksWire() as wire:
            return chunk_stream(wire, values, wire.model, wire.provider)


async def async_answer(
    answer: JsonValue, values: Mapping[str, CallValue], outer: str | None
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    match ANSWER.validate_python(answer):
        case ChatWire(messages=messages):
            arguments = chat_arguments(values, messages)
            arguments["acompletion"] = True
            settled = await settle_outcome(completion_from_arguments(arguments))
            return sync_outcome(settled, values)
        case TextWire(response=response):
            return buffered_text(response)
        case ChunksWire() as wire:
            return chunk_stream(wire, values, outer, None)


def sync_outcome(
    outcome: CompletionOutcome | Awaitable[CompletionOutcome],
    values: Mapping[str, CallValue],
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    match outcome:
        case ModelResponse():
            return text_from_chat(outcome)
        case CustomStreamWrapper():
            return text_stream(outcome, values)
        case Awaitable():
            raise ValueError(CHAT_AWAITABLE)


def text_stream(
    stream: CustomStreamWrapper, values: Mapping[str, CallValue]
) -> TextCompletionStreamWrapper:
    return TextCompletionStreamWrapper(
        completion_stream=stream,
        model=TEXT.validate_python(values.get("model")),
        stream_options=OPTIONS.validate_python(values.get("stream_options")),
        custom_llm_provider=TEXT.validate_python(values.get("custom_llm_provider")),
    )


def chunk_stream(
    wire: ChunksWire, values: Mapping[str, CallValue], model: str | None, provider: str | None
) -> TextCompletionStreamWrapper:
    chunks = FailedChunks(wire.chunks)
    if wire.error is not None:
        headers = wire.error.get("provider_headers")
        fields = wire.error.get("response_headers") if headers is None else headers
        # Only the sync wrapper names a provider. Its synthetic response has no upstream headers.
        if provider is not None:
            wire.error.pop("response_headers", None)
        chunks.error = _build_error(wire.error)
        match chunks.error:
            case StreamError() as failure:
                failure.model = model
                failure.litellm_response_headers = (
                    None if fields is None else Headers(fields, encoding="utf-8")
                )
            case BaseException():
                pass
    named: dict[str, CallValue] = {**values, "model": model, "custom_llm_provider": provider}
    return text_stream(CustomStreamWrapper(chunks), named)


def buffered_text(wire: TextResponseWire) -> TextCompletionResponse:
    choices = [
        TextChoices(
            index=choice["index"],
            text=choice.get("text"),
            finish_reason=choice.get("finish_reason"),
            logprobs=choice.get("logprobs"),
        )
        for choice in wire["choices"]
    ]
    usage = wire.get("usage")
    return TextCompletionResponse(
        id=wire["id"],
        created=wire["created"],
        model=wire.get("model"),
        choices=choices,
        usage=None if usage is None else usage_from_wire(usage),
    )


# convert_dict_to_response.py's convert_chat_to_text_completion, field by field
def text_from_chat(chat: ModelResponse) -> TextCompletionResponse:
    choices = [
        TextChoices(
            index=choice.index,
            text=choice.message.content,
            finish_reason=choice.finish_reason,
            logprobs=None,
        )
        for choice in chat.choices
    ]
    response = TextCompletionResponse(choices=choices)
    response["id"] = chat["id"]
    response["created"] = chat["created"]
    response["model"] = chat["model"]
    response["usage"] = chat.get("usage")
    response["_hidden_params"] = HiddenParams.model_validate(hidden_params(chat))
    return response
