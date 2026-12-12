import asyncio
from pathlib import Path

import litellm
from pydantic import JsonValue, TypeAdapter

__path__ = [str(Path(__file__).with_suffix(""))]

from b1663.fixtures.runtime import Input, observe


def run(input_value: Input) -> JsonValue:
    litellm.suppress_debug_info = True
    result = asyncio.run(observe(input_value))
    return TypeAdapter(JsonValue).validate_python(result)
