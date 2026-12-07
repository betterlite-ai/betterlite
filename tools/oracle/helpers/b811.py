import asyncio
import contextlib
import io
from pathlib import Path
from typing import Final

from pydantic import JsonValue, TypeAdapter

__path__ = [str(Path(__file__).with_suffix(""))]

from b811.fixtures.run import answer
from b811.fixtures.types import Spec

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


def run(input_value: Spec) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        value = asyncio.run(answer(input_value))
    return JSON.validate_python(value)
