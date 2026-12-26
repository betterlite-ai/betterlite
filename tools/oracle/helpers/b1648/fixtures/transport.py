from __future__ import annotations

from typing import Final

import httpx
from litellm.types.llms.custom_http import httpxSpecialProvider
from pydantic import JsonValue

from .records import Certificate, Upstream

AUTHENTICATE_PATH: Final = "/authenticate"


def ssl_verify(params: dict[str, JsonValue]) -> bool:
    match params["ssl_verify"]:
        case bool() as verify:
            return verify
        case None | int() | float() | str() | list() | dict():
            raise ValueError("ssl_verify must be a boolean")


class Transport:
    def __init__(self) -> None:
        self.auth_status = 200
        self.whoami_status = 200
        self.requests: list[Upstream] = []

    def sync_handler(self, *, params: dict[str, JsonValue]) -> SyncHandler:
        return SyncHandler(SyncClient(self, verify_tls=ssl_verify(params), certificate=None))

    def async_handler(
        self, *, llm_provider: httpxSpecialProvider, params: dict[str, JsonValue]
    ) -> AsyncHandler:
        del llm_provider
        return AsyncHandler(self, verify_tls=ssl_verify(params))

    def certificate_client(self, *, cert: tuple[str, str], verify: bool) -> SyncClient:
        return SyncClient(self, verify_tls=verify, certificate=cert)

    def answer(
        self,
        method: str,
        url: str,
        headers: dict[str, str] | None,
        *,
        verify_tls: bool,
        certificate: tuple[str, str] | None,
    ) -> httpx.Response:
        certificate_output: Certificate | None = None
        if certificate is not None:
            certificate_output = Certificate(
                certificate=certificate[0], key=certificate[1]
            )
        self.requests.append(
            Upstream(
                method=method,
                url=url,
                authorization=authorization(headers),
                verify_tls=verify_tls,
                certificate=certificate_output,
            )
        )
        authenticate = url.endswith(AUTHENTICATE_PATH)
        status = self.auth_status if authenticate else self.whoami_status
        if status == 0:
            raise httpx.ConnectError("connection refused")
        text = '{"protected":"abc"}' if authenticate else "{}"
        return httpx.Response(status, text=text, request=httpx.Request(method, url))


def authorization(headers: dict[str, str] | None) -> str | None:
    if headers is None:
        return None
    for name, value in headers.items():
        if name.lower() == "authorization":
            return value
    return None


class SyncClient:
    def __init__(
        self, transport: Transport, *, verify_tls: bool, certificate: tuple[str, str] | None
    ) -> None:
        self.transport = transport
        self.verify_tls = verify_tls
        self.certificate = certificate

    def post(self, url: str, *, content: str | None = None) -> httpx.Response:
        del content
        return self.transport.answer(
            "POST", url, None, verify_tls=self.verify_tls, certificate=self.certificate
        )


class SyncHandler:
    def __init__(self, client: SyncClient) -> None:
        self.client = client


class AsyncHandler:
    def __init__(self, transport: Transport, *, verify_tls: bool) -> None:
        self.transport = transport
        self.verify_tls = verify_tls

    async def get(
        self, url: str, *, headers: dict[str, str] | None = None
    ) -> httpx.Response:
        return self.transport.answer(
            "GET", url, headers, verify_tls=self.verify_tls, certificate=None
        )


class HashicorpVaultClient:
    pass
