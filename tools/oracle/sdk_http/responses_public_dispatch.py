import asyncio
import json
from typing import Literal

import litellm
from litellm.types.llms.openai import ResponsesAPIResponse
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter

JSON = TypeAdapter(JsonValue)


class PublicRun(BaseModel):
    model_config = ConfigDict(extra="forbid")

    mode: Literal["sync", "async"]
    model: str
    input: str


class PublicCall(BaseModel):
    model_config = ConfigDict(extra="forbid")

    runs: list[PublicRun]


async def async_response(run: PublicRun, api_base: str) -> ResponsesAPIResponse:
    response = await litellm.aresponses(run.input, run.model, api_base=api_base)
    if not isinstance(response, ResponsesAPIResponse):
        raise ValueError("a nonstream public call returned a stream")
    return response


def run_response(run: PublicRun, api_base: str) -> JsonValue:
    if run.mode == "async":
        response = asyncio.run(async_response(run, api_base))
    else:
        result = litellm.responses(run.input, run.model, api_base=api_base)
        if not isinstance(result, ResponsesAPIResponse):
            raise ValueError("a nonstream public call returned a stream or coroutine")
        response = result
    return {"result": JSON.validate_json(response.model_dump_json()), "failure": None}


class ResponsesPublicDispatchRequest(BaseModel):
    model_config = ConfigDict(extra="forbid")

    responses_public_dispatch: PublicCall

    def serialize(self, api_base: str) -> str:
        runs = [run_response(run, api_base) for run in self.responses_public_dispatch.runs]
        return json.dumps({"responses_public_dispatch": {"value": {"runs": runs}}})
