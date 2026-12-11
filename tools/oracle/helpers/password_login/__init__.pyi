from pydantic import JsonValue

from .effects import Input


def run(input_value: Input) -> JsonValue: ...
