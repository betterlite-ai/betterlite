import asyncio
import contextlib
import io
from pathlib import Path

from litellm.proxy.management_endpoints import team_endpoints
from pydantic import JsonValue, TypeAdapter

__path__ = [str(Path(__file__).with_suffix(""))]

from b811.fixtures.run import answer
from b811.fixtures.types import Spec


def run(input_value: Spec) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        value = asyncio.run(answer(team_endpoints.router, input_value))
    return TypeAdapter(JsonValue).validate_python(value)
