from collections.abc import Generator
from contextlib import contextmanager
from functools import partial
from types import SimpleNamespace
from typing import Final, Protocol, cast

import httpx
from litellm.proxy.management_endpoints import config_override_endpoints
from litellm.secret_managers import cyberark_secret_manager as cyberark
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

    def sync_handler(self, *, params: dict[str, JsonValue]) -> "SyncHandler":
        client = SyncClient(self, verify=ssl_verify(params), cert=None)
        return SyncHandler(client)

    def async_handler(
        self, *, llm_provider: httpxSpecialProvider, params: dict[str, JsonValue]
    ) -> "AsyncHandler":
        del llm_provider
        return AsyncHandler(self, verify_tls=ssl_verify(params))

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
        self, transport: Transport, *, verify: bool, cert: tuple[str, str] | None
    ) -> None:
        self.transport = transport
        self.verify_tls = verify
        self.certificate = cert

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


class SyncFactory(Protocol):
    def __call__(self, *, params: dict[str, JsonValue]) -> SyncHandler: ...


class AsyncFactory(Protocol):
    def __call__(
        self, *, llm_provider: httpxSpecialProvider, params: dict[str, JsonValue]
    ) -> AsyncHandler: ...


class Endpoints(Protocol):
    get_async_httpx_client: AsyncFactory


class CyberArk:
    _get_httpx_client: SyncFactory
    httpx: SimpleNamespace

    @contextmanager
    def connect(self, transport: Transport) -> Generator[None]:
        saved_client, saved_httpx = self._get_httpx_client, self.httpx
        self._get_httpx_client = transport.sync_handler
        response: type[httpx.Response] = httpx.Response
        self.httpx = SimpleNamespace(
            Client=partial(SyncClient, transport),
            HTTPStatusError=httpx.HTTPStatusError,
            Timeout=httpx.Timeout,
            Response=response,
        )
        try:
            yield
        finally:
            self._get_httpx_client, self.httpx = saved_client, saved_httpx


@contextmanager
def clients(transport: Transport) -> Generator[None]:
    manager = cast(CyberArk, cyberark)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/secret_managers/cyberark_secret_manager.py#L92-L99
    endpoints = cast(Endpoints, config_override_endpoints)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/config_override_endpoints.py#L916
    saved = endpoints.get_async_httpx_client
    with CyberArk.connect(manager, transport):
        endpoints.get_async_httpx_client = transport.async_handler
        try:
            yield
        finally:
            endpoints.get_async_httpx_client = saved
