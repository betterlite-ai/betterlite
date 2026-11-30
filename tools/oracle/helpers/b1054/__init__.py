from collections.abc import Mapping
from typing import Final

from fastapi.testclient import TestClient
from litellm.proxy._types import ProxyException
from pydantic import JsonValue

from .adapter import FakeLogging, Router, caller_of, install
from .app import App, apply_config
from .wire import JSON, JOB, Answer, Call, Input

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


def first(calls: list[JsonValue]) -> JsonValue | None:
    return calls[0] if calls else None


def success(hooks: FakeLogging) -> dict[str, JsonValue] | None:
    return hooks.successes[0] if hooks.successes else None


def failure(hooks: FakeLogging) -> dict[str, JsonValue] | None:
    return hooks.failures[0] if hooks.failures else None


def executor_of(router: Router | None) -> JsonValue | None:
    return None if router is None else first(router.calls)


def body_of(call: Call) -> str:
    body = call.get("body")
    return "{}" if body is None else body


def answer_for(call: Call) -> Answer:
    hooks, router, sdk = install(call, apply_config)
    client = TestClient(App(caller_of(call)))
    try:
        response = client.request("POST", url_for(call), content=body_of(call))
    except ProxyException as exc:
        return {
            "status": int(exc.code) if exc.code else 500,
            "job": None,
            "error": JSON.validate_python(exc.to_dict()),
            "headers": {},
            "sdk": first(sdk.calls),
            "executor": executor_of(router),
            "success": success(hooks),
            "failure": failure(hooks),
        }
    parsed = JOB.validate_json(response.content)
    return {
        "status": response.status_code,
        "job": {"id": parsed.id, "status": parsed.status},
        "error": None,
        "headers": filtered_headers(dict(response.headers)),
        "sdk": first(sdk.calls),
        "executor": executor_of(router),
        "success": success(hooks),
        "failure": failure(hooks),
    }


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
