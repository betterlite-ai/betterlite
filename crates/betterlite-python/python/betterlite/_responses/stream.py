from collections.abc import AsyncIterator, Iterator
from typing import Final

from pydantic import TypeAdapter
from typing_extensions import Self, override

from betterlite._completion.errors import raise_native_error
from betterlite._native import NativeResponsesError, NativeResponsesStream
from betterlite.types.utils.base import ResponseObject

EVENT: Final[TypeAdapter[ResponseObject]] = TypeAdapter(ResponseObject)


# LiteLLM's BaseResponsesAPIStreamingIterator over one native stream: each event is its own object
class BaseResponsesAPIStreamingIterator(Iterator[ResponseObject], AsyncIterator[ResponseObject]):
    _stream: NativeResponsesStream

    def __init__(self, stream: NativeResponsesStream) -> None:
        self._stream = stream

    @override
    def __iter__(self) -> Self:
        return self

    @override
    def __next__(self) -> ResponseObject:
        try:
            chunk = self._stream.next_chunk()
        except NativeResponsesError as failure:
            raise_native_error(failure)
        if chunk is None:
            raise StopIteration
        return EVENT.validate_json(chunk)

    @override
    def __aiter__(self) -> Self:
        return self

    @override
    async def __anext__(self) -> ResponseObject:
        try:
            chunk = await self._stream.anext_chunk()
        except NativeResponsesError as failure:
            raise_native_error(failure)
        if chunk is None:
            raise StopAsyncIteration
        return EVENT.validate_json(chunk)

    # closing after the end does nothing and does not raise
    def close(self) -> None:
        self._stream.close()

    async def aclose(self) -> None:
        await self._stream.aclose()
