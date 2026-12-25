import litellm
from fastapi.testclient import TestClient
from pydantic import JsonValue

from .adapter import JSON, PROCESSED, PROXY, SCRIPT, Answer, Call, FakeCounter, Input
from .app import App

litellm.suppress_debug_info = True


def install(call: Call) -> FakeCounter:
    PROCESSED.clear()
    SCRIPT.reply = call["compact_reply"]
    SCRIPT.failure = call["compact_failure"]
    SCRIPT.handled = 0
    PROXY.master_key = None if call["authorized"] else "oracle-master"
    counter = FakeCounter(call["counter_tokens"])
    PROXY.token_counter = counter
    return counter


def answer_for(call: Call) -> Answer:
    counter = install(call)
    response = TestClient(App(), raise_server_exceptions=False).post(
        call["path"],
        json=call["body"],
    )
    return {
        "status": response.status_code,
        "body": JSON.validate_json(response.content),
        "counted": counter.counted,
        "processed": list(PROCESSED),
        "handled": SCRIPT.handled,
    }


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
