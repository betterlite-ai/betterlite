from collections.abc import AsyncIterator, Iterator

from typing_extensions import override

from betterlite._completion.errors import raise_native_error
from betterlite._native import NativeInteractionsError, NativeInteractionsStream
from betterlite.types.utils.base import ResponseObject


class InteractionsStream(Iterator[ResponseObject], AsyncIterator[ResponseObject]):
    def __init__(self, native: NativeInteractionsStream) -> None:
        self._native = native

    @override
    def __next__(self) -> ResponseObject:
        try:
            return decode(self._native.next_chunk(), StopIteration)
        except NativeInteractionsError as failure:
            raise_native_error(failure)

    @override
    async def __anext__(self) -> ResponseObject:
        try:
            return decode(await self._native.anext_chunk(), StopAsyncIteration)
        except NativeInteractionsError as failure:
            raise_native_error(failure)

    def close(self) -> None:
        self._native.close()

    async def aclose(self) -> None:
        await self._native.aclose()


def decode(
    event: str | None, end: type[StopIteration] | type[StopAsyncIteration],
) -> ResponseObject:
    if event is None:
        raise end
    return ResponseObject.model_validate_json(event)
