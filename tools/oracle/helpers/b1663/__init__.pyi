from pydantic import JsonValue

from b1663.fixtures.runtime import Input

def run(input_value: Input) -> JsonValue: ...
