from pydantic import JsonValue

from b3125.fixtures.runtime import Input

def run(input_value: Input) -> JsonValue: ...
