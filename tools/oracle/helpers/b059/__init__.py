import asyncio

from litellm.models.end_user import LiteLLM_EndUserTable
from litellm.proxy._types import ProxyException
from litellm.proxy.management_endpoints import customer_endpoints
from litellm.types.proxy.management_endpoints import common_daily_activity as activity_types
from pydantic import JsonValue
from starlette.exceptions import HTTPException
from starlette.requests import Request
from starlette.types import Scope

from .support import (
    DEFAULT_PAGE,
    DEFAULT_PAGE_SIZE,
    JSON,
    ActivityStep,
    Board,
    FakePrismaClient,
    InfoStep,
    Input,
    ListStep,
    Recorder,
    call_view,
    caller_for,
    install_proxy,
    proxy_status,
    restore_proxy,
    routes_view,
)

LIST_PATH: str = "/customer/list"


async def info_answer(step: InfoStep, client: FakePrismaClient) -> JsonValue:
    database = client if step["database"] else None
    saved = install_proxy(database)
    try:
        response = await customer_endpoints.end_user_info(end_user_id=step["end_user_id"])
    except ProxyException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return {"status": proxy_status(raised)}
    except HTTPException as raised:
        return {"status": raised.status_code}
    finally:
        restore_proxy(saved)
    return {"status": 200, "body": JSON.validate_json(response.model_dump_json())}


async def list_answer(step: ListStep, client: FakePrismaClient) -> JsonValue:
    database = client if step["database"] else None
    saved = install_proxy(database)
    headers: list[tuple[bytes, bytes]] = []
    scope: Scope = {"type": "http", "method": "GET", "path": LIST_PATH, "headers": headers}
    try:
        response = await customer_endpoints.list_end_user(
            http_request=Request(scope=scope), user_api_key_dict=caller_for(step["role"])
        )
    except ProxyException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return {"status": proxy_status(raised)}
    except HTTPException as raised:
        return {"status": raised.status_code}
    finally:
        restore_proxy(saved)
    body: list[JsonValue] = [JSON.validate_json(row.model_dump_json()) for row in response]
    return {"status": 200, "body": body}


async def activity_answer(
    step: ActivityStep, client: FakePrismaClient, board: Board, recorder: Recorder
) -> JsonValue:
    board.events.clear()
    database = client if step["database"] else None
    saved = install_proxy(database)
    page = DEFAULT_PAGE if step["page"] is None else step["page"]
    size = DEFAULT_PAGE_SIZE if step["page_size"] is None else step["page_size"]
    try:
        pending: asyncio.Future[activity_types.SpendAnalyticsPaginatedResponse] = (
            asyncio.ensure_future(
                customer_endpoints.get_customer_daily_activity(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/customer_endpoints.py#L906
                    end_user_ids=step["end_user_ids"],
                    exclude_end_user_ids=step["exclude_end_user_ids"],
                    start_date=step["start_date"],
                    end_date=step["end_date"],
                    model=step["model"],
                    api_key=step["api_key"],
                    page=page,
                    page_size=size,
                    user_api_key_dict=caller_for(step["role"]),
                )
            )
        )
        await pending
    except HTTPException as raised:
        events = list[JsonValue](board.events)
        return {"status": raised.status_code, "events": events}
    except ProxyException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        events = list[JsonValue](board.events)
        return {"status": proxy_status(raised), "events": events}
    finally:
        restore_proxy(saved)
    events = list[JsonValue](board.events)
    call = recorder.latest()
    if call is None:
        raise ValueError("the activity recorder received no call")
    return {"status": 200, "call": call_view(call), "events": events}


async def answers(input_value: Input, recorder: Recorder) -> JsonValue:
    board = Board()
    rows = [
        LiteLLM_EndUserTable(
            user_id=row["user_id"], blocked=row["blocked"], alias=row["alias"]
        )
        for row in input_value["rows"]
    ]
    client = FakePrismaClient(board, rows)
    info: list[JsonValue] = [await info_answer(step, client) for step in input_value["info"]]
    listed: list[JsonValue] = [
        await list_answer(step, client) for step in input_value["list_steps"]
    ]
    activity: list[JsonValue] = [
        await activity_answer(step, client, board, recorder)
        for step in input_value["activity"]
    ]
    output: dict[str, JsonValue] = {
        "routes": routes_view(),
        "info": info,
        "list": listed,
        "activity": activity,
    }
    return output


def run(input_value: Input) -> JsonValue:
    recorder = Recorder()
    object.__setattr__(customer_endpoints, "get_daily_activity", recorder)
    return asyncio.run(answers(input_value, recorder))
