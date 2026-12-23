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
            event = self._native.next_chunk()
        except NativeInteractionsError as failure:
            raise_native_error(failure)
        if event is None:
            raise StopIteration
        return ResponseObject.model_validate_json(event)

    @override
    async def __anext__(self) -> ResponseObject:
        try:
            event = await self._native.anext_chunk()
        except NativeInteractionsError as failure:
            raise_native_error(failure)
        if event is None:
            raise StopAsyncIteration
        return ResponseObject.model_validate_json(event)

    def close(self) -> None:
        self._native.close()

    async def aclose(self) -> None:
        await self._native.aclose()
