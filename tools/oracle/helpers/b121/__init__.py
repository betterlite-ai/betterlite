import os
from collections.abc import Callable
from importlib import import_module
from pathlib import Path
from threading import Thread
from typing import Never, NotRequired, Protocol, TypedDict, Unpack, runtime_checkable

import granian
import uvicorn
from click.testing import CliRunner
from granian.constants import Interfaces
from granian.http import HTTP1Settings
from litellm.proxy import proxy_cli
from litellm.rust_bridge import fork_guard
from pydantic import BaseModel, ConfigDict
from typing_extensions import override


class Input(TypedDict):
    argv: list[str]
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


class ListenerCapturedError(Exception):
    def __init__(self, listener: Listener) -> None:
        super().__init__("reached server startup")
        self.listener = listener


class MissingLaunchError(Exception):
    pass


def tls_files(
    cert: str | os.PathLike[str] | None, key: str | os.PathLike[str] | None
) -> TlsFiles | None:
    if cert is None or key is None:
        return None
    return TlsFiles(certfile=os.fspath(cert), keyfile=os.fspath(key))


class UvicornArgs(TypedDict):
    app: str
    host: str
    port: int
    server_header: bool
    workers: int
    loop: NotRequired[str]
    timeout_keep_alive: NotRequired[int]
    limit_concurrency: NotRequired[int]
    limit_max_requests: NotRequired[int]
    limit_max_requests_jitter: NotRequired[int]
    ssl_certfile: NotRequired[str]
    ssl_keyfile: NotRequired[str]


def capture_uvicorn(**kwargs: Unpack[UvicornArgs]) -> Never:
    config = uvicorn.Config(**kwargs)
    limit = config.limit_max_requests
    requests = (
        None
        if limit is None
        else RequestLimit(limit=limit, jitter=config.limit_max_requests_jitter)
    )
    raise ListenerCapturedError(
        Listener(
            keep_alive_seconds=config.timeout_keep_alive,
            limit_concurrency=config.limit_concurrency,
            max_requests=requests,
            tls=tls_files(config.ssl_certfile, config.ssl_keyfile),
        )
    )


class GunicornConfig(Protocol):
    keepalive: int
    max_requests: int
    max_requests_jitter: int
    certfile: str | None
    keyfile: str | None


class Application(Protocol):
    cfg: GunicornConfig


def capture_gunicorn(app: Application) -> Never:
    config = app.cfg
    requests = (
        None
        if config.max_requests == 0
        else RequestLimit(limit=config.max_requests, jitter=config.max_requests_jitter)
    )
    raise ListenerCapturedError(
        Listener(
            keep_alive_seconds=config.keepalive,
            limit_concurrency=None,
            max_requests=requests,
            tls=tls_files(config.certfile, config.keyfile),
        )
    )


class GranianArgs(TypedDict, total=False):
    target: str
    address: str
    port: int
    workers: int
    interface: Interfaces
    websockets: bool
    runtime_threads: int
    ssl_cert: Path
    ssl_key: Path


class GranianProbe:
    def __init__(self, **kwargs: Unpack[GranianArgs]) -> None:
        self.tls = tls_files(kwargs.get("ssl_cert"), kwargs.get("ssl_key"))

    def serve(self) -> Never:
        settings = HTTP1Settings()
        raise ListenerCapturedError(
            Listener(
                keep_alive_seconds=settings.header_read_timeout // 1000,
                limit_concurrency=None,
                max_requests=None,
                tls=self.tls,
            )
        )


class FreePort(proxy_cli.ProxyInitializationHelpers):
    @staticmethod
    @override
    def _is_port_in_use(port: int) -> bool:
        return False


class DisabledProcessHook:
    def __call__(self, *_args: str) -> None:
        return None


@runtime_checkable
class ProxyModule(Protocol):
    ProxyInitializationHelpers: type[proxy_cli.ProxyInitializationHelpers]
    start_query_engine_reaper: Callable[[], Thread | None]


@runtime_checkable
class ForkModule(Protocol):
    reserve_process_for_forking: Callable[[str], None]


@runtime_checkable
class UvicornModule(Protocol):
    run: Callable[..., None]


class ApplicationClass(Protocol):
    run: Callable[[Application], None]


@runtime_checkable
class GunicornModule(Protocol):
    BaseApplication: ApplicationClass


class GranianServer(Protocol):
    def serve(self) -> None: ...


@runtime_checkable
class GranianModule(Protocol):
    Granian: Callable[..., GranianServer]


class Launchers(BaseModel):
    model_config = ConfigDict(arbitrary_types_allowed=True)
    cli: ProxyModule
    guard: ForkModule
    uvicorn: UvicornModule
    gunicorn: GunicornModule
    granian: GranianModule


def run(input_value: Input) -> Listener:
    modules = Launchers.model_validate(
        {
            "cli": proxy_cli,
            "guard": fork_guard,
            "uvicorn": uvicorn,
            "gunicorn": import_module("gunicorn.app.base"),
            "granian": granian,
        }
    )
    environment = os.environ.copy()
    helpers = modules.cli.ProxyInitializationHelpers
    reaper = modules.cli.start_query_engine_reaper
    reserve = modules.guard.reserve_process_for_forking
    server = modules.uvicorn.run
    application = modules.gunicorn.BaseApplication
    launch = application.run
    constructor = modules.granian.Granian
    try:
        modules.cli.ProxyInitializationHelpers = FreePort
        modules.cli.start_query_engine_reaper = DisabledProcessHook()
        modules.guard.reserve_process_for_forking = DisabledProcessHook()
        modules.uvicorn.run = capture_uvicorn
        application.run = capture_gunicorn
        modules.granian.Granian = GranianProbe
        result = CliRunner().invoke(
            proxy_cli.run_server,
            input_value["argv"],
            env=input_value["env"],
            catch_exceptions=False,
        )
        raise MissingLaunchError(result.output) from result.exception
    except ListenerCapturedError as captured:
        return captured.listener
    finally:
        modules.granian.Granian = constructor
        application.run = launch
        modules.uvicorn.run = server
        modules.guard.reserve_process_for_forking = reserve
        modules.cli.start_query_engine_reaper = reaper
        modules.cli.ProxyInitializationHelpers = helpers
        os.environ.clear()
        os.environ.update(environment)
