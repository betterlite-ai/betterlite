import asyncio
from typing import Final

import litellm
from litellm.constants import LITELLM_PROXY_ADMIN_NAME
from litellm.models.team import LiteLLM_TeamTableCachedObj
from litellm.proxy import proxy_server
from litellm.proxy._types import GenerateKeyRequest, GenerateKeyResponse, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints.key_management_endpoints import (
    _common_key_generation_helper,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L1172-L1562
)
from pydantic import TypeAdapter
from starlette.exceptions import HTTPException

from .records import Call, HttpFailure, Input, ResponseOut, StepOut
from .tables import FakePrisma, Recorder

CALLER: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
REQUEST: Final[TypeAdapter[GenerateKeyRequest]] = TypeAdapter(GenerateKeyRequest)
TEAM: Final[TypeAdapter[LiteLLM_TeamTableCachedObj]] = TypeAdapter(LiteLLM_TeamTableCachedObj)


def response_out(response: GenerateKeyResponse) -> ResponseOut:
    return {
        "key": response.key,
        "token": response.token,
        "token_id": response.token_id,
        "max_budget": response.max_budget,
        "budget_id": response.budget_id,
    }


def run(input_value: Input) -> list[StepOut]:
    litellm.suppress_debug_info = True
    return [asyncio.run(run_step(call)) for call in input_value["calls"]]


async def run_step(call: Call) -> StepOut:
    recorder = Recorder(fail=call["fail"])
    proxy_server.prisma_client = FakePrisma(recorder, call["organization"], call["memberships"])
    proxy_server.user_api_key_cache = UserApiKeyCache()
    proxy_server.general_settings = {}
    proxy_server.llm_router = None
    proxy_server.premium_user = False
    proxy_server.litellm_proxy_admin_name = LITELLM_PROXY_ADMIN_NAME
    litellm.default_key_generate_params = call["defaults"]
    request = REQUEST.validate_python(call["body"])
    caller = CALLER.validate_python(call["caller"])
    team = None if call["team"] is None else TEAM.validate_python(call["team"])
    try:
        response = await _common_key_generation_helper(request, caller, None, team)
    except HTTPException as error:
        raised = HttpFailure.model_validate(error, from_attributes=True)
        return {
            "outcome": "error",
            "status": raised.status_code,
            "detail": raised.detail,
            "effects": recorder.effects,
            "insert": recorder.inserted,
            "response": None,
        }
    return {
        "outcome": "ok",
        "status": None,
        "detail": None,
        "effects": recorder.effects,
        "insert": recorder.inserted,
        "response": response_out(response),
    }
