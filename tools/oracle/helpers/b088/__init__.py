from typing import Final

import httpx2
from fastapi.testclient import TestClient
from litellm.proxy._types import ProxyException
from pydantic import JsonValue

from b1054 import filtered_headers
from b1054.app import App

from .fakes import Hooks, Router, Sdk, install
from .wire import ERROR_BODY, JSON, SUCCESS, VALIDATION, Answer, Call, Input, caller_of

UNPROCESSABLE: Final = 422
BAD_REQUEST: Final = 400
DEFAULT_BODY: Final = "{}"


def url_for(call: Call) -> str:
    path = call["path"]
    query = call.get("query")
    if not query:
        return path
    return f"{path}?{query}"


def body_of(call: Call) -> str:
    body = call.get("body")
    if body is None:
        return DEFAULT_BODY
    return body


def first(calls: list[JsonValue]) -> JsonValue | None:
    if not calls:
        return None
    return calls[0]


def first_success(calls: list[dict[str, JsonValue]]) -> dict[str, JsonValue] | None:
    if not calls:
        return None
    return calls[0]


def base_answer(status: int, router: Router | None, sdk: Sdk, hooks: Hooks) -> Answer:
    return {
        "status": status,
        "validation": None,
        "error": None,
        "job": None,
        "page": None,
        "headers": {},
        "sdk": first(sdk.calls),
        "executor": None if router is None else first(router.calls),
        "success": first_success(hooks.successes),
        "failure": first_success(hooks.failures),
        "statuses": hooks.statuses,
    }


def success(response: httpx2.Response, router: Router | None, sdk: Sdk, hooks: Hooks) -> Answer:
    body = JSON.validate_json(response.content)
    answer = base_answer(response.status_code, router, sdk, hooks)
    answer["headers"] = filtered_headers(dict(response.headers))
    if body is None:
        return answer
    parsed = SUCCESS.validate_python(body)
    if parsed.id is None:
        answer["page"] = body
        return answer
    answer["job"] = {
        "id": parsed.id,
        "status": parsed.status,
        "training_file": parsed.training_file,
    }
    return answer


def invalid(response: httpx2.Response, router: Router | None, sdk: Sdk, hooks: Hooks) -> Answer:
    parsed = VALIDATION.validate_json(response.content)
    answer = base_answer(response.status_code, router, sdk, hooks)
    answer["headers"] = filtered_headers(dict(response.headers))
    issues: list[JsonValue] = []
    for entry in parsed.detail:
        issue: JsonValue = {"type": entry.type, "loc": entry.loc, "msg": entry.msg}
        issues.append(issue)
    answer["validation"] = issues
    return answer


def failed(response: httpx2.Response, router: Router | None, sdk: Sdk, hooks: Hooks) -> Answer:
    parsed = ERROR_BODY.validate_json(response.content)
    answer = base_answer(response.status_code, router, sdk, hooks)
    answer["headers"] = filtered_headers(dict(response.headers))
    answer["error"] = parsed.error
    return answer


def answer_for(call: Call) -> Answer:
    hooks, router, sdk = install(call)
    client = TestClient(App(caller_of(call)))
    body = body_of(call)
    headers = {"content-type": "application/json"} if body else {}
    try:
        response = client.request(call["method"], url_for(call), content=body, headers=headers)
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        refusal: JsonValue = {
            "message": error.message,
            "type": error.type,
            "param": error.param,
            "code": error.code,
        }
        answer = base_answer(int(error.code), router, sdk, hooks)
        answer["error"] = refusal
        return answer
    if response.status_code == UNPROCESSABLE:
        return invalid(response, router, sdk, hooks)
    if response.status_code < BAD_REQUEST:
        return success(response, router, sdk, hooks)
    return failed(response, router, sdk, hooks)


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
