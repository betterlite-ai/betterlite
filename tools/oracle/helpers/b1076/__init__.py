from pydantic import JsonValue

from .calls import answer_for
from .wire import JSON, Answer, Input


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
