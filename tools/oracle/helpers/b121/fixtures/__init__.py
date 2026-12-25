import os
import socket
from collections.abc import Generator
from contextlib import contextmanager
from pathlib import Path
from typing import Protocol, TypedDict
from unittest.mock import patch

import granian
import gunicorn.app.base
import uvicorn
from granian.http import HTTP1Settings
from litellm.proxy import proxy_cli
from litellm.proxy.proxy_cli import ProxyInitializationHelpers
from litellm.rust_bridge import fork_guard
from pydantic import JsonValue


class RequestLimit(TypedDict):
    limit: int
    jitter: int


class TlsFiles(TypedDict):
    certfile: str
    keyfile: str


class Listener(TypedDict):
    keep_alive_seconds: int
    limit_concurrency: int | None
    max_requests: RequestLimit | None
    tls: TlsFiles | None


class ServerReachedError(Exception):
    def __init__(
        self,
        keep_alive_seconds: int,
        limit_concurrency: int | None,
        max_requests: RequestLimit | None,
        tls: TlsFiles | None,
    ) -> None:
        super().__init__("the launcher reached its serve call")
        self.listener = Listener(
            keep_alive_seconds=keep_alive_seconds,
            limit_concurrency=limit_concurrency,
            max_requests=max_requests,
            tls=tls,
        )


class GunicornConfig(Protocol):
    keepalive: int
    max_requests: int
    max_requests_jitter: int
    certfile: str | None
    keyfile: str | None


class GunicornApplication(Protocol):
    cfg: GunicornConfig


def tls_files(
    certfile: str | os.PathLike[str] | None, keyfile: str | os.PathLike[str] | None
) -> TlsFiles | None:
    if certfile is None or keyfile is None:
        return None
    return TlsFiles(certfile=os.fspath(certfile), keyfile=os.fspath(keyfile))


def request_limit(limit: int | None, jitter: int) -> RequestLimit | None:
    if limit is None:
        return None
    return RequestLimit(limit=limit, jitter=jitter)


def stop_uvicorn(self: uvicorn.Server, sockets: list[socket.socket] | None = None) -> None:
    del sockets
    config = self.config
    limit = request_limit(config.limit_max_requests, config.limit_max_requests_jitter)
    tls = tls_files(config.ssl_certfile, config.ssl_keyfile)
    raise ServerReachedError(config.timeout_keep_alive, config.limit_concurrency, limit, tls)


def stop_gunicorn(self: GunicornApplication) -> None:
    config = self.cfg
    count = None if config.max_requests == 0 else config.max_requests
    limit = request_limit(count, config.max_requests_jitter)
    tls = tls_files(config.certfile, config.keyfile)
    raise ServerReachedError(config.keepalive, None, limit, tls)


class StopGranian:
    def __init__(
        self, *, ssl_cert: Path | None = None, ssl_key: Path | None = None, **_options: JsonValue
    ) -> None:
        self.tls = tls_files(ssl_cert, ssl_key)

    def serve(self) -> None:
        settings = HTTP1Settings()
        raise ServerReachedError(settings.header_read_timeout // 1000, None, None, self.tls)


@contextmanager
def stopped_servers() -> Generator[None]:
    with (
        patch.object(ProxyInitializationHelpers, "_is_port_in_use", return_value=False),
        patch.object(proxy_cli, "start_query_engine_reaper", return_value=None),
        patch.object(fork_guard, "reserve_process_for_forking", return_value=None),
        patch.object(uvicorn.Server, "run", stop_uvicorn),
        patch.object(gunicorn.app.base.BaseApplication, "run", stop_gunicorn),
        patch.object(granian, "Granian", StopGranian),
    ):
        yield
