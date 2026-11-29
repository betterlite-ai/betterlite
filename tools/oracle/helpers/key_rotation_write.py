import asyncio
from typing import TypedDict
from unittest import mock

import litellm
from litellm.proxy import proxy_server
from litellm.proxy._types import RegenerateKeyRequest
from litellm.proxy.management_endpoints import key_management_endpoints
from litellm.proxy.management_endpoints.key_management_endpoints import get_new_token
from pydantic import BaseModel, JsonValue
from starlette.exceptions import HTTPException


class Step(TypedDict):
    data: dict[str, JsonValue] | None
    minimum_custom_key_length: int
    generated_key_length: int
    random_byte: int
    disable_custom_api_keys: bool


class Input(TypedDict):
    steps: list[Step]


class StepResult(TypedDict):
    token: str | None
    status: int | None
    detail: str | None


class RaisedHttp(BaseModel):
    status_code: int
    detail: str | dict[str, str]


def run(input_value: Input) -> list[StepResult]:
    try:
        return [asyncio.run(run_step(step)) for step in input_value["steps"]]
    finally:
        proxy_server.general_settings = {}
        litellm.key_generation_settings = None


async def run_step(step: Step) -> StepResult:
    proxy_server.general_settings = {
        "disable_custom_api_keys": step["disable_custom_api_keys"],
    }
    data = None if step["data"] is None else RegenerateKeyRequest.model_validate(step["data"])
    randomness = bytes([step["random_byte"]]) * step["generated_key_length"]
    with (
        mock.patch.object(key_management_endpoints, "MINIMUM_CUSTOM_KEY_LENGTH", step["minimum_custom_key_length"]),
        mock.patch.object(key_management_endpoints, "LENGTH_OF_LITELLM_GENERATED_KEY", step["generated_key_length"]),
        mock.patch("secrets.token_bytes", return_value=randomness),
    ):
        try:
            token = await get_new_token(data)
        except HTTPException as error:
            raised = RaisedHttp.model_validate(error, from_attributes=True)
            return {
                "token": None,
                "status": raised.status_code,
                "detail": detail_text(raised.detail),
            }
    return {"token": token, "status": None, "detail": None}


def detail_text(detail: str | dict[str, str]) -> str:
    match detail:
        case str():
            return detail
        case dict():
            return detail.get("error", "")
