import asyncio
import contextlib
import io
from typing import Final

import litellm
from pydantic import JsonValue, TypeAdapter

from .flags import log_flags
from .post import post_script
from .results import validate_result
from .wire import Answer, Call

CALL: Final[TypeAdapter[Call]] = TypeAdapter(Call)


def answer(call: Call) -> Answer:
    function = call["function"]
    if function == "log_flags":
        return log_flags(call)
    if function == "validate_result":
        return validate_result(call)
    return asyncio.run(post_script(call.get("post")))


def run(input_value: dict[str, JsonValue]) -> Answer:
    litellm.suppress_debug_info = True
    parsed = CALL.validate_python(input_value)
    with contextlib.redirect_stdout(io.StringIO()):
        return answer(parsed)
