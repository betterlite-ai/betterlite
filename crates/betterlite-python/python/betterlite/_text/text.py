from collections.abc import Awaitable, Mapping
from typing import Annotated, Final, Literal, Protocol, TypeAlias, runtime_checkable

from httpx2 import Headers
from pydantic import BaseModel, Field, JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict, override

from betterlite._completion import CustomStreamWrapper, errors
from betterlite._completion.completion import completion_from_arguments, settle_outcome
from betterlite._completion.errors import ErrorPayload, _build_error, _response, _text_value
from betterlite._completion.stream import ChunkSource, CompletionOutcome, usage_from_wire
from betterlite._completion.wire import WireUsage
from betterlite._cost.objects import hidden_params
from betterlite._endpoints import (
    CallPayload,
    CallValue,
    model_from_arguments,
    read_settings,
    to_call_payload,
)
from betterlite._endpoints.runner import JSON
from betterlite._native import NativeTextError, NativeTextSession, NativeTextStream
from betterlite._text.stream import ChunkList, TextCompletionStreamWrapper
from betterlite.exceptions import ContextWindowExceededError
from betterlite.exceptions._openai_base import APIStatusError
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
    response_content: NotRequired[list[int]]
PAYLOAD: Final[TypeAdapter[StreamPayload]] = TypeAdapter(StreamPayload)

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
AnswerKind: TypeAlias = Annotated[TextWire | ChatWire | ChunksWire, Field(discriminator="kind")]
ANSWER: Final[TypeAdapter[AnswerKind]] = TypeAdapter(AnswerKind)

def text_completion(
    prompt: JsonValue, model: str | None = None, best_of: int | None = None,
    echo: bool | None = None, frequency_penalty: float | None = None,
    logit_bias: JsonValue = None, logprobs: int | None = None, max_tokens: int | None = None,
    n: int | None = None, presence_penalty: float | None = None, stop: JsonValue = None,
    stream: bool | None = None, stream_options: JsonValue = None, suffix: str | None = None,
    temperature: float | None = None, top_p: float | None = None, user: str | None = None,
    api_base: str | None = None, api_version: str | None = None, api_key: str | None = None,
    model_list: JsonValue = None, custom_llm_provider: str | None = None,
    *args: JsonValue,
    **kwargs: CallValue,
) -> TextCompletionResponse | TextCompletionStreamWrapper:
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
    payload = text_payload(values)
    try:
        answer = NativeTextSession("{}").text_completion(payload.text, payload.blobs)
    except NativeTextError as failure:
        errors.raise_native_error(failure)
    match answer:
        case NativeTextStream():
            return live_stream(answer, values, answer.model, answer.provider)
        case str():
            return sync_answer(JSON.validate_json(answer), values)

async def atext_completion(
    *args: JsonValue, **kwargs: CallValue
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    # main.py reads the model before it awaits, so a call with no model raises at the call
    _ = model_from_arguments(args, kwargs)
    positional = dict(zip(NAMED_ARGUMENTS, args, strict=False))
    values: dict[str, CallValue] = {**kwargs, **positional}
    outer = TEXT.validate_python(values.get("model"))
    engine = TEXT.validate_python(values.pop("engine", None))
    if engine is not None and values.get("model") is None:
        values["model"] = engine
    payload = text_payload(values, acompletion=True)
    try:
        answer = await NativeTextSession("{}").atext_completion(payload.text, payload.blobs)
    except NativeTextError as failure:
        errors.raise_native_error(failure)
    match answer:
        case NativeTextStream():
            return live_stream(answer, values, outer, None)
        case str():
            return await async_answer(JSON.validate_json(answer), values)

def text_payload(values: Mapping[str, CallValue], *, acompletion: bool = False) -> CallPayload:
    arguments = passing_arguments(values)
    arguments.update(acompletion=acompletion, prompt=values.get("prompt"))
    payload: dict[str, CallValue] = {"arguments": arguments, "settings": read_settings(SETTINGS)}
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
        case ChunksWire() as row if row.model is not None:
            return live_stream(ChunkList(row.chunks), values, row.model, row.provider, row.error)
        case ChunksWire(chunks=chunks):
            return text_stream(CustomStreamWrapper(ChunkList(chunks)), values)

async def async_answer(
    answer: JsonValue, values: Mapping[str, CallValue]
) -> TextCompletionResponse | TextCompletionStreamWrapper:
    match ANSWER.validate_python(answer):
        case ChatWire(messages=messages):
            arguments = chat_arguments(values, messages)
            arguments["acompletion"] = True
            settled = await settle_outcome(completion_from_arguments(arguments))
            return sync_outcome(settled, values)
        case TextWire() | ChunksWire():
            return sync_answer(answer, values)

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

class LiveChunks:
    def __init__(self, source: ChunkSource, model: str | None, provider: str | None) -> None:
        self.source, self.model, self.provider = source, model, provider
        self.close, self.aclose = source.close, source.aclose
        self.error: StreamPayload | None = None
    def next_chunk(self) -> str | None:
        try:
            chunk = self.source.next_chunk()
        except NativeTextError as failure:
            data = PAYLOAD.validate_json(failure.payload)
            raise stream_error(data, self.model, self.provider) from failure
        if chunk is None and self.error is not None:
            payload, self.error = self.error, None
            raise stream_error(payload, self.model, self.provider)
        return chunk
    async def anext_chunk(self) -> str | None:
        if self.error is not None:
            return self.next_chunk()
        try:
            return await self.source.anext_chunk()
        except NativeTextError as failure:
            data = PAYLOAD.validate_json(failure.payload)
            raise stream_error(data, self.model, self.provider) from failure

def live_stream(
    live: ChunkSource, values: Mapping[str, CallValue], model: str | None, provider: str | None,
    error: StreamPayload | None = None,
) -> TextCompletionStreamWrapper:
    chunks = LiveChunks(live, model, provider)
    chunks.error = error
    named: dict[str, CallValue] = {**values, "model": model, "custom_llm_provider": provider}
    return text_stream(CustomStreamWrapper(chunks), named)

def stream_error(payload: StreamPayload, model: str | None, provider: str | None) -> BaseException:
    fields = payload.get("provider_headers") or payload.get("response_headers")
    if provider is not None:
        payload.pop("response_headers", None)
    if payload["type"] == "ContextWindowExceededError" and "response_content" in payload:
        error: BaseException = ContextWindowExceededError(
            _text_value(payload.get("message")), _text_value(model),
            _text_value(payload.get("llm_provider")), _response(payload),
        )
    else:
        error = _build_error(payload)
    match error:
        case StreamError() as failure:
            failure.model = model
            supplied = None if fields is None else Headers(fields, encoding="utf-8")
            failure.litellm_response_headers = supplied
        case BaseException():
            pass
    content = payload.get("response_content")
    match error:
        case APIStatusError(response=response) if content is not None and response is not None:
            response.content = bytes(content)
        case BaseException():
            pass
    return error

def buffered_text(wire: TextResponseWire) -> TextCompletionResponse:
    choices = [TextChoices(**choice) for choice in wire["choices"]]
    usage = wire.get("usage")
    return TextCompletionResponse(
        id=wire["id"], created=wire["created"], model=wire.get("model"), choices=choices,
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
