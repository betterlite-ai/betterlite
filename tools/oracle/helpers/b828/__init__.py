import asyncio

import litellm
from pydantic import JsonValue

from .fixtures.answers import Input, answer_for

litellm.suppress_debug_info = True


def run(input_value: Input) -> JsonValue:
    with asyncio.Runner() as runner:
        return runner.run(answer_for(input_value))
