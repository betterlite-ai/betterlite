from collections.abc import Awaitable, Callable

from betterlite._endpoints.payload import CallValue
from betterlite._native_completion import NativeError

class NativeRealtimeError(NativeError): ...

class NativeRealtimeSession:
    def __init__(self, settings: str, dynamic_callbacks: CallValue = None) -> None: ...
    def aclient_secret(self, payload: str, blobs: list[bytes]) -> Awaitable[str]: ...
    def atranscription_session(self, payload: str, blobs: list[bytes]) -> Awaitable[str]: ...
    def acalls(self, payload: str, blobs: list[bytes]) -> Awaitable[str]: ...
    def arealtime(
        self,
        payload: str,
        receive_text: Callable[[], Awaitable[str]],
        send_text: Callable[[str], Awaitable[None]],
        close: Callable[[int, str | None], Awaitable[None]],
        scope_headers: list[tuple[str, str]],
    ) -> Awaitable[None]: ...
