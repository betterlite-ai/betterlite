import os
import socket
from pathlib import Path
from typing import Protocol, TypedDict

import granian
import gunicorn.app.base  # type: ignore[import-untyped]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_cli.py#L535-L538
import uvicorn
from click.testing import CliRunner
from granian.http import HTTP1Settings
from litellm.proxy.proxy_cli import run_server
from pydantic import JsonValue


class Input(TypedDict):
    args: list[str]
    env: dict[str, str]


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


def run(input_value: Input) -> Listener:
    saved = dict(os.environ)
    uvicorn.Server.run = stop_uvicorn  # type: ignore[method-assign]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_cli.py#L1545-L1548
    gunicorn.app.base.BaseApplication.run = stop_gunicorn  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_cli.py#L632
    granian.Granian = StopGranian  # type: ignore[assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_cli.py#L485-L516
    try:
        result = CliRunner().invoke(run_server, input_value["args"])
    finally:
        os.environ.clear()
        os.environ.update(saved)
    reached = result.exception
    if reached is None:
        raise RuntimeError(result.output)
    match reached:
        case ServerReachedError():
            return reached.listener
        case BaseException():
            raise RuntimeError(result.output) from reached
