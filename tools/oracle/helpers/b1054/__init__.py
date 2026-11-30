from collections.abc import Mapping
from typing import Final

from fastapi.testclient import TestClient
from litellm.proxy._types import ProxyException
from pydantic import JsonValue

from .adapter import FakeLogging, Router, caller_of, install
from .app import App, apply_config
from .wire import JOB, JSON, Answer, Call, Input

KEPT: Final = {
    "x-litellm-model-id",
    "x-litellm-cache-key",
    "x-litellm-model-api-base",
    "x-litellm-model-region",
    "x-litellm-version",
}


def url_for(call: Call) -> str:
    prefix = "/v1" if call.get("alias") is True else ""
    path = f"{prefix}/fine_tuning/jobs/{call['job_id']}/cancel"
    query = call.get("query")
    return path if not query else f"{path}?{query}"


def filtered_headers(headers: Mapping[str, str]) -> dict[str, str]:
    filtered: dict[str, str] = {}
    for name, value in headers.items():
        if name.lower() not in KEPT:
            continue
        filtered[name.lower()] = value
    return filtered


def body_of(call: Call) -> str:
    body = call.get("body")
    return "{}" if body is None else body


def answer_for(call: Call) -> Answer:
    hooks, router, sdk = install(call, apply_config)
    client = TestClient(App(caller_of(call)))
    try:
        response = client.request("POST", url_for(call), content=body_of(call))
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        refusal: JsonValue = {
            "message": error.message,
            "type": error.type,
            "param": error.param,
            "code": error.code,
        }
        return {
            "status": int(error.code),
            "job": None,
            "error": refusal,
            "headers": {},
            "sdk": sdk.calls[0] if sdk.calls else None,
            "executor": None if router is None else router.calls[0] if router.calls else None,
            "success": hooks.successes[0] if hooks.successes else None,
            "failure": hooks.failures[0] if hooks.failures else None,
        }
    parsed = JOB.validate_json(response.content)
    return {
        "status": response.status_code,
        "job": {"id": parsed.id, "status": parsed.status},
        "error": None,
        "headers": filtered_headers(dict(response.headers)),
        "sdk": sdk.calls[0] if sdk.calls else None,
        "executor": None if router is None else router.calls[0] if router.calls else None,
        "success": hooks.successes[0] if hooks.successes else None,
        "failure": hooks.failures[0] if hooks.failures else None,
    }


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
