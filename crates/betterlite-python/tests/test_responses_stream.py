import asyncio
import importlib
from collections.abc import AsyncIterator, Awaitable, Coroutine, Iterator
from typing import Final, Protocol, TypeAlias, runtime_checkable

import pytest
from pydantic import JsonValue, TypeAdapter
from responses_server import GOOD_KEY, GOOD_MODEL, ResponsesServer
from typing_extensions import TypedDict

from betterlite._responses.results import ResponsesAnswer
from betterlite.responses.main import aresponses, responses

INPUT: Final = "hi"
EVENT_COUNT: Final = 4
TEXT_DELTA: Final = "response.output_text.delta"

ResultOrCoroutine: TypeAlias = ResponsesAnswer | Coroutine[None, None, ResponsesAnswer]
EventRow: TypeAlias = tuple[str, JsonValue, JsonValue]


@runtime_checkable
class Dumpable(Protocol):
    def model_dump(self, *, exclude_none: bool = False) -> dict[str, JsonValue]: ...


@runtime_checkable
class StreamOf(Protocol):
    def __iter__(self) -> Iterator[Dumpable]: ...


@runtime_checkable
class AsyncStreamOf(Protocol):
    def __aiter__(self) -> AsyncIterator[Dumpable]: ...
    def __anext__(self) -> Awaitable[Dumpable]: ...


@runtime_checkable
class Closing(Protocol):
    def close(self) -> None: ...
    def aclose(self) -> Coroutine[None, None, None]: ...


class SyncCall(Protocol):
    def __call__(self, *args: JsonValue, **kwargs: JsonValue) -> JsonValue: ...


class AsyncCall(Protocol):
    def __call__(self, *args: JsonValue, **kwargs: JsonValue) -> Awaitable[JsonValue]: ...


class LiteLLM(Protocol):
    def __getattr__(self, name: str) -> SyncCall: ...


class LiteLLMAsync(Protocol):
    def __getattr__(self, name: str) -> AsyncCall: ...


class ResponseView(TypedDict, total=False):
    output: list[JsonValue]
    status: str


class EventView(TypedDict, total=False):
    type: str
    delta: str
    response: ResponseView


EVENT_VIEW: Final[TypeAdapter[EventView]] = TypeAdapter(EventView)
LITELLM: LiteLLM = importlib.import_module("litellm")
LITELLM_ASYNC: LiteLLMAsync = importlib.import_module("litellm")


def stream_of(result: ResultOrCoroutine) -> StreamOf:
    match result:
        case StreamOf():
            return result
        case object():
            raise AssertionError("the call did not answer with a stream")


def async_stream_of(result: ResultOrCoroutine) -> AsyncStreamOf:
    match result:
        case AsyncStreamOf():
            return result
        case object():
            raise AssertionError("the call did not answer with an async stream")


def closing_of(stream: StreamOf) -> Closing:
    match stream:
        case Closing():
            return stream
        case object():
            raise AssertionError("the stream has no close methods")


def reference_stream(result: JsonValue) -> StreamOf:
    match result:
        case StreamOf():
            return result
        case object():
            raise AssertionError("the reference call did not answer with a stream")


def reference_async_stream(result: JsonValue) -> AsyncStreamOf:
    match result:
        case AsyncStreamOf():
            return result
        case object():
            raise AssertionError("the reference call did not answer with an async stream")


def event_row(event: Dumpable) -> EventRow:
    view = EVENT_VIEW.validate_python(event.model_dump(exclude_none=True))
    event_type = view["type"]
    if event_type == TEXT_DELTA:
        return (event_type, view.get("delta"), None)
    response = view.get("response")
    output: JsonValue = None
    if response is not None:
        output = response.get("output")
    return (event_type, None, output)


def our_stream(server_url: str) -> StreamOf:
    return stream_of(
        responses(input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY, stream=True)
    )


def reference_stream_of(server_url: str) -> StreamOf:
    return reference_stream(
        LITELLM.responses(
            input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY, stream=True
        )
    )


def test_stream_matches_litellm() -> None:
    with ResponsesServer() as server:
        ours = [event_row(event) for event in our_stream(server.url)]
        reference = [event_row(event) for event in reference_stream_of(server.url)]
    assert len(ours) == EVENT_COUNT
    assert ours == reference
    assert ours[0][0] == "response.created"
    assert ours[0][2] == []
    assert ours[-1][0] == "response.completed"


def test_stream_ends_and_closes() -> None:
    with ResponsesServer() as server:
        stream = our_stream(server.url)
        events = list(stream)
        assert len(events) == EVENT_COUNT
        with pytest.raises(StopIteration):
            next(iter(stream))
        closing = closing_of(stream)
        closing.close()
        asyncio.run(closing.aclose())


def test_async_stream_matches_ref() -> None:
    with ResponsesServer() as server:
        ours = asyncio.run(async_answers(server.url))
        reference = [event_row(event) for event in reference_stream_of(server.url)]
    assert len(ours) == EVENT_COUNT
    assert ours == reference


async def async_answers(server_url: str) -> list[EventRow]:
    answered: JsonValue = await LITELLM_ASYNC.aresponses(
        input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY, stream=True
    )
    reference = [event_row(event) async for event in reference_async_stream(answered)]
    stream = async_stream_of(
        await aresponses(
            input=INPUT, model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY, stream=True
        )
    )
    ours = [event_row(event) async for event in stream]
    with pytest.raises(StopAsyncIteration):
        await stream.__anext__()
    assert reference == ours
    return ours
