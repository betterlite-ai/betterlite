from typing import Final

import litellm
from fastapi.testclient import TestClient

from .app import App, caller_for
from .fixtures.state import PROXY, install
from .wire import JSON, Answer, Call, Input, Output

SETTINGS_PATH: Final = "/coordination_redis/settings"
TEST_PATH: Final = "/coordination_redis/settings/test"

# LiteLLM's debug banner must not share stdout with the oracle's JSON line
litellm.suppress_debug_info = True


def headers_for(call: Call) -> dict[str, str]:
    changed_by = call.get("changed_by")
    if changed_by is None:
        return {}
    return {"litellm-changed-by": changed_by}


def answer_for(call: Call) -> Answer:
    run = install(call)
    client = TestClient(App(caller_for(call)), raise_server_exceptions=False)
    method = call["method"]
    url = TEST_PATH if method == "test" else SETTINGS_PATH
    headers = headers_for(call)
    body = call.get("body")
    if method == "get":
        response = client.request("GET", url, headers=headers)
    elif body is None:
        response = client.request("POST", url, headers=headers)
    else:
        response = client.request("POST", url, headers=headers, json=body)
    return {
        "status": response.status_code,
        "body": JSON.validate_json(response.content),
        "stored": run.table.written,
        "invalidated": PROXY.invalidated,
        "audit": run.audit,
        "probe": {
            "built": run.counts.built,
            "pinged": run.counts.pinged,
            "disconnected": run.counts.disconnected,
        },
    }


def run(input_value: Input) -> Output:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return {"calls": answers}
