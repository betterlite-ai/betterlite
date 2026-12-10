import os
from typing import Literal, TypedDict

from click.testing import CliRunner
from litellm.proxy.proxy_cli import run_server

SKIP_MESSAGE = "LiteLLM: Setup complete. Skipping server startup as requested."


class Input(TypedDict):
    operation: Literal[
        "skip_server_startup",
        "metrics_port_equal_to_port",
        "unknown_flag",
        "num_workers_env",
    ]
    args: list[str]
    env: dict[str, str]


class SkipOutput(TypedDict):
    exit_code: int
    skipped: bool


class MetricsOutput(TypedDict):
    exit_code: int
    message: str


class UnknownOutput(TypedDict):
    exit_code: int
    names_flag: bool


class WorkersOutput(TypedDict):
    exit_code: int
    num_workers: str


def _usage_message(stderr: str) -> str:
    lines = [line for line in stderr.splitlines() if line.strip()]
    if not lines:
        return ""
    return lines[-1].removeprefix("Error: ")


def run(input_value: Input) -> SkipOutput | MetricsOutput | UnknownOutput | WorkersOutput:
    result = CliRunner().invoke(run_server, input_value["args"])
    operation = input_value["operation"]
    if operation == "skip_server_startup":
        return SkipOutput(
            exit_code=result.exit_code,
            skipped=SKIP_MESSAGE in result.stdout,
        )
    if operation == "metrics_port_equal_to_port":
        return MetricsOutput(
            exit_code=result.exit_code,
            message=_usage_message(result.stderr),
        )
    if operation == "unknown_flag":
        return UnknownOutput(
            exit_code=result.exit_code,
            names_flag=input_value["args"][0] in result.stderr,
        )
    return WorkersOutput(
        exit_code=result.exit_code,
        num_workers=os.environ["NUM_WORKERS"],
    )
