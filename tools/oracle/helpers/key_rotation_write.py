import asyncio
import base64
import secrets
from typing import Final, TypedDict

import litellm
from litellm.constants import (
    LENGTH_OF_LITELLM_GENERATED_KEY as GENERATED_KEY_LENGTH,
)
from litellm.constants import (
    MINIMUM_CUSTOM_KEY_LENGTH,
)
from litellm.proxy import proxy_server
from litellm.proxy._types import RegenerateKeyRequest
from litellm.proxy.management_endpoints.key_management_endpoints import get_new_token
from pydantic import BaseModel, JsonValue, TypeAdapter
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


REGENERATE: Final[TypeAdapter[RegenerateKeyRequest]] = TypeAdapter(RegenerateKeyRequest)
RAISED: Final[TypeAdapter[RaisedHttp]] = TypeAdapter(RaisedHttp)


class FixedToken:
    def __init__(self, byte: int, length: int) -> None:
        self.byte: int = byte
        self.length: int = length

    def __call__(self, nbytes: int | None = None) -> str:
        length = self.length if nbytes is None else nbytes
        randomness = bytes([self.byte]) * length
        return base64.urlsafe_b64encode(randomness).decode("ascii").rstrip("=")


def run(input_value: Input) -> list[StepResult]:
    try:
        return [asyncio.run(run_step(step)) for step in input_value["steps"]]
    finally:
        proxy_server.general_settings = {}
        litellm.key_generation_settings = None


async def run_step(step: Step) -> StepResult:
    if step["minimum_custom_key_length"] != MINIMUM_CUSTOM_KEY_LENGTH:
        raise ValueError("the case sets a custom key minimum other than the default")
    if step["generated_key_length"] != GENERATED_KEY_LENGTH:
        raise ValueError("the case sets a generated key length other than the default")
    proxy_server.general_settings = {"disable_custom_api_keys": step["disable_custom_api_keys"]}
    data = None if step["data"] is None else REGENERATE.validate_python(step["data"])
    original = secrets.token_urlsafe
    secrets.token_urlsafe = FixedToken(step["random_byte"], step["generated_key_length"])
    try:
        token = await get_new_token(data)
    except HTTPException as error:
        raised = RAISED.validate_python(error, from_attributes=True)
        return {"token": None, "status": raised.status_code, "detail": detail_text(raised.detail)}
    finally:
        secrets.token_urlsafe = original
    return {"token": token, "status": None, "detail": None}


def detail_text(detail: str | dict[str, str]) -> str:
    match detail:
        case str():
            return detail
        case dict():
            return detail["error"]
