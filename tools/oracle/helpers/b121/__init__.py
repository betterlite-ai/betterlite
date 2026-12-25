import os
from typing import TypedDict

from click.testing import CliRunner
from litellm.proxy.proxy_cli import run_server

from .fixtures import Listener, ServerReachedError, stopped_servers


class Input(TypedDict):
    args: list[str]
    env: dict[str, str]


def run(input_value: Input) -> Listener:
    saved = dict(os.environ)
    try:
        with stopped_servers():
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
