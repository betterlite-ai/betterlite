import os
from typing import Final

import httpx

from litellm.llms.openai import organization_costs

MODE_VARIABLE: Final = "CAPTURE_BILLING_FIXTURE"
ADMIN_KEY: Final = "oracle-admin"
BILLING_SCHEME: Final = "https"
BILLING_HOST: Final = "api.openai.com"
BILLING_PATH: Final = "/v1/organization/costs"
BUCKET_WIDTH: Final = "1d"
PAGE_LIMIT: Final = "180"
BUCKET_SECONDS: Final = 86_400
NO_REMAINDER: Final = 0
SINGLE_VALUE: Final = 1
FIRST_DAY_OFFSET: Final = 1
FIRST_DAY_AMOUNT: Final = 10.0
LATER_DAY_AMOUNT: Final = 5.0
START_TIME_PARAMETER: Final = "start_time"
END_TIME_PARAMETER: Final = "end_time"
BUCKET_WIDTH_PARAMETER: Final = "bucket_width"
LIMIT_PARAMETER: Final = "limit"
PAGE_PARAMETER: Final = "page"
PROJECT_IDS_PARAMETER: Final = "project_ids[]"
PROJECT_IDS: Final = frozenset({"proj-alpha", "proj-beta"})
SUCCESS: Final = "success"
ZERO_BILL: Final = "zero_bill"
PROVIDER_FAILURE: Final = "provider_failure"
OK_STATUS: Final = 200
FAILURE_STATUS: Final = 500
MISMATCH_STATUS: Final = 599
BILLING_FAILURE_TEXT: Final = "billing unavailable"


def _single(params: httpx.QueryParams, name: str) -> str | None:
    values = params.get_list(name)
    if not values:
        return None
    if len(values) > SINGLE_VALUE:
        return None
    return values[0]


def _window(request: httpx.Request) -> tuple[int, int] | None:
    params = request.url.params
    start = _single(params, START_TIME_PARAMETER)
    end = _single(params, END_TIME_PARAMETER)
    if start is None or end is None or not start.isdigit() or not end.isdigit():
        return None
    start_seconds = int(start)
    end_seconds = int(end)
    span = end_seconds - start_seconds
    checks = (
        _single(params, BUCKET_WIDTH_PARAMETER) == BUCKET_WIDTH,
        _single(params, LIMIT_PARAMETER) == PAGE_LIMIT,
        _single(params, PAGE_PARAMETER) is None,
        set(params.get_list(PROJECT_IDS_PARAMETER)) <= PROJECT_IDS,
    )
    windowed = span > 0 and span % BUCKET_SECONDS == NO_REMAINDER and all(checks)
    if not windowed:
        return None
    return start_seconds, end_seconds


def _mismatch(request: httpx.Request) -> str | None:
    if (
        request.url.scheme != BILLING_SCHEME
        or request.url.host != BILLING_HOST
        or request.url.path != BILLING_PATH
    ):
        return f"unexpected billing url {request.url}"
    if request.headers.get("authorization") != f"Bearer {ADMIN_KEY}":
        return "unexpected billing authorization header"
    return None


def _reject(reason: str) -> httpx.Response:
    return httpx.Response(MISMATCH_STATUS, text=f"capture billing fixture: {reason}")


def _day_bucket(start: int, offset: int) -> dict[str, object]:
    amount = FIRST_DAY_AMOUNT if offset == NO_REMAINDER else LATER_DAY_AMOUNT
    bucket: dict[str, object] = {
        "start_time": start + offset * BUCKET_SECONDS,
        "results": [{"amount": {"value": amount, "currency": "usd"}}],
    }
    return bucket


def _buckets(start: int, end: int) -> list[dict[str, object]]:
    day_count = (end - start) // BUCKET_SECONDS
    first = _day_bucket(start, NO_REMAINDER)
    later = [_day_bucket(start, offset) for offset in range(FIRST_DAY_OFFSET, day_count)]
    return [first, *later]


def _billing_response(mode: str, request: httpx.Request) -> httpx.Response:
    mismatch = _mismatch(request)
    if mismatch is not None:
        return _reject(mismatch)
    window = _window(request)
    if window is None:
        return _reject(f"unexpected billing query {request.url.params}")
    if mode == ZERO_BILL:
        return httpx.Response(OK_STATUS, json={"data": []})
    if mode == PROVIDER_FAILURE:
        return httpx.Response(FAILURE_STATUS, text=BILLING_FAILURE_TEXT)
    if mode != SUCCESS:
        return _reject(f"unknown capture billing mode {mode}")
    return httpx.Response(OK_STATUS, json={"data": _buckets(*window)})


class _BillingHandler:
    def __init__(self, mode: str) -> None:
        self._mode = mode

    def __call__(self, request: httpx.Request) -> httpx.Response:
        return _billing_response(self._mode, request)


class _ClientFactory:
    def __init__(self, client: httpx.AsyncClient) -> None:
        self._client = client

    def __call__(self, *_args: object, **_kwargs: object) -> httpx.AsyncClient:
        return self._client


def install_capture_billing() -> None:
    mode = os.environ[MODE_VARIABLE]
    client = httpx.AsyncClient(transport=httpx.MockTransport(_BillingHandler(mode)))
    object.__setattr__(organization_costs, "get_async_httpx_client", _ClientFactory(client))
