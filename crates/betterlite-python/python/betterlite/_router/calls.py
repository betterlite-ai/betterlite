import json
from collections.abc import AsyncIterator, Awaitable, Callable, Generator, Sequence
from contextlib import contextmanager
from typing import Final, Literal, Protocol, TypeAlias, overload

from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, override

from betterlite._completion.arguments import (
    JSON,
    JSON_OBJECT,
    CallValue,
    messages_value,
    response_format_value,
    timeout_value,
)
from betterlite._completion.completion import (
    LOGGER,
    SKIPPED_KWARGS,
    check_mock_tiers,
    mock_errors,
    mock_reply,
    mock_value,
    reject_unsupported_arguments,
)
from betterlite._completion.errors import ErrorPayload, raise_native_error
from betterlite._completion.mock import mock_response_value, provider_name
from betterlite._completion.stream import ChunkSource, CustomStreamWrapper
from betterlite._completion.wire import WireResponse
from betterlite._native import (
    NativeError,
    NativeRouter,
    NativeRouterChatStream,
    NativeRouterMessagesStream,
)
from betterlite.exceptions._text import RetryText
from betterlite.types.utils import Message, ModelResponse, ModelResponseStream

Messages: TypeAlias = Sequence[dict[str, JsonValue] | Message]


class RouterReply(WireResponse):
    _hidden_params: NotRequired[dict[str, JsonValue] | None]


class RouterFailure(ErrorPayload):
    num_retries: NotRequired[int | None]
    max_retries: NotRequired[int | None]


class ItemFailure(RouterFailure):
    error: Literal[True]


REPLY: Final[TypeAdapter[RouterReply]] = TypeAdapter(RouterReply)
FAILURE: Final[TypeAdapter[RouterFailure]] = TypeAdapter(RouterFailure)
BATCH: Final[TypeAdapter[list[ItemFailure | RouterReply]]] = TypeAdapter(
    list[ItemFailure | RouterReply]
)


def request_text(model: str, messages: JsonValue, kwargs: dict[str, CallValue]) -> str:
    reject_unsupported_arguments(kwargs)
    check_mock_tiers(kwargs)
    if kwargs.get("logger_fn") is not None:
        LOGGER.warning("logger_fn is not called: the completion runs in Rust")
    request: dict[str, JsonValue] = {"model": model, "messages": messages}
    stream = kwargs.get("stream") is True
    for name, value in kwargs.items():
        if value is None:
            continue
        if name == "mock_response":
            provider = provider_name(kwargs.get("custom_llm_provider"))
            match value:
                case ModelResponseStream():
                    request[name] = mock_response_value(value, model, provider)
                case object():
                    request[name] = mock_value(value, model, provider, stream=stream)
        elif name == "response_format":
            request[name] = response_format_value(value)
        elif name == "timeout":
            request[name] = timeout_value(value)
        elif name not in SKIPPED_KWARGS:
            request[name] = JSON.validate_python(value)
    return json.dumps(request)


def restore_retries(mapped: Exception | RetryText, payload: RouterFailure) -> None:
    match mapped:
        case RetryText():
            mapped.num_retries = payload.get("num_retries")
            mapped.max_retries = payload.get("max_retries")
        case Exception():
            pass


def router_error(error: NativeError) -> Exception:
    payload = FAILURE.validate_json(str(error))
    if payload["type"] == "ValueError":
        return ValueError(payload.get("message"))
    try:
        raise_native_error(error)
    except Exception as mapped:
        if mapped.__cause__ is not error:
            raise
        restore_retries(mapped, payload)
        return mapped


@contextmanager
def native_errors() -> Generator[None, None, None]:
    try:
        yield
    except NativeError as error:
        raise router_error(error) from error


class ChatSource(ChunkSource, Protocol):
    def hidden_params(self) -> str: ...


class RouterStream(CustomStreamWrapper):
    def __init__(self, source: ChatSource) -> None:
        super().__init__(source)
        self._read_hidden = source.hidden_params

    @property
    def _hidden_params(self) -> dict[str, JsonValue]:
        with native_errors():
            return JSON_OBJECT.validate_json(self._read_hidden())

    @override
    def __next__(self) -> ModelResponseStream:
        with native_errors():
            return super().__next__()

    @override
    async def __anext__(self) -> ModelResponseStream:
        with native_errors():
            return await super().__anext__()


class MessagesSource(Protocol):
    def anext_chunk(self) -> Awaitable[bytes | None]: ...
    def aclose(self) -> Awaitable[None]: ...
    def hidden_params(self) -> str: ...


class MessagesStream(AsyncIterator[bytes]):
    def __init__(self, source: MessagesSource) -> None:
        self._source = source

    @property
    def _hidden_params(self) -> dict[str, JsonValue]:
        with native_errors():
            return JSON_OBJECT.validate_json(self._source.hidden_params())

    @override
    async def __anext__(self) -> bytes:
        with native_errors():
            chunk = await self._source.anext_chunk()
        if chunk is None:
            raise StopAsyncIteration
        return chunk

    async def aclose(self) -> None:
        await self._source.aclose()

def model_response(reply: RouterReply, mock: CallValue = None) -> ModelResponse:
    hidden = reply.pop("_hidden_params", None)
    response = mock_reply(reply, mock)
    if hidden is not None:
        response._hidden_params = hidden  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/utils.py#L2088-L2094
    return response

def chat_result(
    answer: str | NativeRouterChatStream, mock: CallValue,
) -> ModelResponse | RouterStream:
    match answer:
        case str():
            return model_response(REPLY.validate_json(answer), mock)
        case NativeRouterChatStream():
            return RouterStream(answer)

async def dispatch_chat(
    call: Callable[[str], Awaitable[str | NativeRouterChatStream]],
    request: str, mock: CallValue = None,
) -> ModelResponse | RouterStream:
    with native_errors():
        return chat_result(await call(request), mock)


def model_groups(model: str | list[str]) -> str:
    match model:
        case str():
            return model
        case list():
            return ",".join(model)


def chat_request(
    model: str, messages: Messages, kwargs: dict[str, CallValue],
) -> tuple[str, Exception | None]:
    prompt = messages_value(list(messages))
    try:
        request = request_text(model, prompt, kwargs)
    except mock_errors(kwargs.get("mock_response")) as error:
        kwargs["mock_response"] = "registered"
        return request_text(model, prompt, kwargs), error
    return request, None


class RouterCalls:
    def __init__(self, native_router: NativeRouter) -> None:
        self._native_router = native_router
        self.default_litellm_params: dict[str, CallValue] = {}

    def completion(
        self, model: str, messages: Messages, **kwargs: CallValue
    ) -> ModelResponse | RouterStream:
        # the mock is encoded here, so it needs the stream flag the Router default supplies
        if kwargs.get("stream") is None:
            kwargs["stream"] = self.default_litellm_params.get("stream")
        request, failure = chat_request(model, messages, kwargs)
        with native_errors():
            if failure is not None:
                self._native_router.registration.register_prices(request)
                raise failure
            return chat_result(self._native_router.completion(request), kwargs.get("mock_response"))

    async def acompletion(
        self, model: str, messages: Messages,
        stream: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L2783
        **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        kwargs["stream"] = stream
        request, failure = chat_request(model, messages, kwargs)
        if failure is not None:
            with native_errors():
                await self._native_router.registration.aregister_prices(request)
            raise failure
        call = self._native_router.acompletion
        return await dispatch_chat(call, request, kwargs.get("mock_response"))

    async def anthropic_messages(
        self, model: str, messages: Messages, **kwargs: CallValue
    ) -> dict[str, JsonValue] | MessagesStream | bytes:
        request = request_text(model, messages_value(list(messages)), kwargs)
        with native_errors():
            answer = await self._native_router.anthropic_messages(request)
        match answer:
            case str():
                return JSON_OBJECT.validate_json(answer)
            case NativeRouterMessagesStream():
                return MessagesStream(answer)
            case bytes():
                return answer

    async def abatch_completion_one_model_multiple_requests(  # ast-grep-ignore: no-long-names
        self, model: str, messages: Sequence[Messages], **kwargs: CallValue
    ) -> list[ModelResponse | Exception]:
        batches = [messages_value(list(batch)) for batch in messages]
        try:
            request = request_text(model, batches, kwargs)
        except Exception as failure:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4275-L4278
            return [failure for _batch in batches]
        with native_errors():
            answer = await self._native_router.batch_one_model_multiple_requests(request)
        results: list[ModelResponse | Exception] = []
        for item in BATCH.validate_json(answer):
            if "error" in item:
                results.append(router_error(NativeError(json.dumps(item))))
            else:
                results.append(model_response(item))
        return results

    @overload
    async def abatch_completion_fastest_response(  # ast-grep-ignore: no-long-names
        self, model: str | list[str], messages: Messages, stream: Literal[True], **kwargs: CallValue
    ) -> RouterStream: ...

    @overload
    async def abatch_completion_fastest_response(  # ast-grep-ignore: no-long-names
        self, model: str | list[str], messages: Messages,
        stream: Literal[False] = ..., **kwargs: CallValue,
    ) -> ModelResponse: ...

    async def abatch_completion_fastest_response(  # ast-grep-ignore: no-long-names
        self,
        model: str | list[str],
        messages: Messages,
        stream: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4310
        **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        kwargs["stream"] = stream
        try:
            request = request_text(model_groups(model), messages_value(list(messages)), kwargs)
        except Exception as failure:
            raise Exception("All tasks failed") from failure  # noqa: TRY002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4375
        return await dispatch_chat(self._native_router.batch_fastest_response, request)
