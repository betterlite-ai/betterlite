import asyncio
from typing import Final, Literal, Protocol, TypeAlias, TypedDict

import litellm
from fastapi.exceptions import HTTPException
from litellm.exceptions import ModifyResponseException
from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.policy_engine import pipeline_executor as pipeline
from litellm.proxy.policy_engine.pipeline_executor import PipelineExecutor
from litellm.types.proxy.policy_engine.pipeline_types import PipelineStep
from pydantic import JsonValue, TypeAdapter

_MemberValue: TypeAlias = dict[str, object]
_Cache: TypeAlias = object

_JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
_OBJECT: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
_FIELDS: Final[TypeAdapter[_MemberValue]] = TypeAdapter(dict[str, object])
_STEPS: Final[TypeAdapter[list[dict[str, JsonValue]]]] = TypeAdapter(list[dict[str, JsonValue]])
_MEMBERS: Final[TypeAdapter[_MemberValue]] = TypeAdapter(dict[str, object])


class NoScript(TypedDict):
    kind: Literal["none"]


class MapScript(TypedDict):
    kind: Literal["map"]
    value: JsonValue


class EchoScript(TypedDict):
    kind: Literal["echo"]


class HttpScript(TypedDict):
    kind: Literal["http"]
    status: int
    detail: str


class ModifyScript(TypedDict):
    kind: Literal["modify"]
    message: str


class ErrorScript(TypedDict):
    kind: Literal["error"]
    message: str


Script: TypeAlias = NoScript | MapScript | EchoScript | HttpScript | ModifyScript | ErrorScript


class HttpFailure(TypedDict):
    kind: Literal["http"]
    status: int
    detail: str


class ModifyFailure(TypedDict):
    kind: Literal["modify"]
    message: str


class OtherFailure(TypedDict):
    kind: Literal["other"]
    message: str


Failure: TypeAlias = HttpFailure | ModifyFailure | OtherFailure


class GuardrailRecord(TypedDict, total=False):
    guardrail_name: str | None


class GuardrailDocument(TypedDict):
    name: str
    scan_raw_request: bool
    pre: Script
    post: Script


class RestoreCall(TypedDict):
    function: Literal["restore_request_guardrails"]
    working: dict[str, JsonValue]
    request: dict[str, JsonValue]


class ActionCall(TypedDict):
    function: Literal["action_for_outcome"]
    step: dict[str, JsonValue]
    outcome: Literal["pass", "fail", "error"]


class ExtractCall(TypedDict):
    function: Literal["extract_error_message"]
    failure: Failure


class AppendCall(TypedDict):
    function: Literal["append_guardrail_information"]
    data: dict[str, JsonValue]
    entries: list[JsonValue]


class CarryCall(TypedDict):
    function: Literal["carry_guardrail_information"]
    working: dict[str, JsonValue]
    request: dict[str, JsonValue]


class ExecuteCall(TypedDict):
    function: Literal["execute_steps"]
    mode: Literal["pre_call", "post_call"]
    steps: list[dict[str, JsonValue]]
    data: dict[str, JsonValue]
    guardrails: list[GuardrailDocument]


Input: TypeAlias = RestoreCall | ActionCall | ExtractCall | AppendCall | CarryCall | ExecuteCall

_RECORDS: Final[TypeAdapter[list[GuardrailRecord]]] = TypeAdapter(list[GuardrailRecord])


class Scripted(Protocol):
    pre: Script
    post: Script


def failure_exception(failure: Failure) -> Exception:
    if failure["kind"] == "http":
        return HTTPException(status_code=failure["status"], detail=failure["detail"])
    if failure["kind"] == "modify":
        return ModifyResponseException(
            message=failure["message"], model="test", request_data=_OBJECT.validate_json("{}")
        )
    return ValueError(failure["message"])


def answer(script: Script, data: dict[str, JsonValue]) -> JsonValue:
    if script["kind"] == "none":
        return None
    if script["kind"] == "map":
        return script["value"]
    if script["kind"] == "echo":
        return data.get("response")
    if script["kind"] == "http":
        raise HTTPException(status_code=script["status"], detail=script["detail"])
    if script["kind"] == "modify":
        raise ModifyResponseException(message=script["message"], model="test", request_data=data)
    raise ValueError(script["message"])


async def scripted_pre(
    self: Scripted,
    user_api_key_dict: UserAPIKeyAuth,
    cache: _Cache,
    data: dict[str, JsonValue],
    call_type: str,
) -> JsonValue:
    del user_api_key_dict, cache, call_type
    return answer(self.pre, data)


async def scripted_post(
    self: Scripted,
    data: dict[str, JsonValue],
    user_api_key_dict: UserAPIKeyAuth,
    response: JsonValue,
) -> JsonValue:
    del user_api_key_dict, response
    return answer(self.post, data)


def scripted_guardrail(document: GuardrailDocument) -> CustomGuardrail:
    members = _MEMBERS.validate_json("{}")
    members["pre"] = document["pre"]
    members["post"] = document["post"]
    members["scan_raw_request"] = document["scan_raw_request"]
    members["async_pre_call_hook"] = scripted_pre
    members["async_post_call_success_hook"] = scripted_post
    return type("Scripted", (CustomGuardrail,), members)(guardrail_name=document["name"])  # type: ignore[no-any-return,misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/custom_guardrail.py#L180


def without_duration(value: JsonValue) -> JsonValue:
    document = _OBJECT.validate_python(value)
    steps = _STEPS.validate_python(document.get("step_results"))
    for step in steps:
        del step["duration_seconds"]
    document["step_results"] = _JSON.validate_python(steps)
    return _JSON.validate_python(document)


def execute_steps(call: ExecuteCall) -> JsonValue:
    guardrails = [scripted_guardrail(document) for document in call["guardrails"]]
    previous = litellm.callbacks  # type: ignore[misc]  # pyright: ignore[reportUnknownVariableType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L181
    litellm.callbacks.extend(guardrails)  # type: ignore[misc]  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L181
    try:
        steps = [PipelineStep.model_validate(step) for step in call["steps"]]
        result = asyncio.run(
            PipelineExecutor.execute_steps(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/policy_engine/pipeline_executor.py#L361
                steps=steps,
                mode=call["mode"],
                data=dict(call["data"]),
                user_api_key_dict=UserAPIKeyAuth(),
                call_type="completion",
                policy_name="test-pipeline",
            )
        )
    finally:
        litellm.callbacks[:] = previous  # type: ignore[misc]  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L181
    dumped = _JSON.validate_python(result.model_dump())  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/proxy/policy_engine/pipeline_types.py#L79
    return without_duration(dumped)


def run(input_value: Input) -> JsonValue:
    if input_value["function"] == "restore_request_guardrails":
        working = _OBJECT.validate_python(input_value["working"])
        request = _OBJECT.validate_python(input_value["request"])
        restored = pipeline._restore_request_guardrails(working, request)  # type: ignore[misc]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/policy_engine/pipeline_executor.py#L642
        return _JSON.validate_python(restored)
    if input_value["function"] == "action_for_outcome":
        step = PipelineStep.model_validate(input_value["step"])
        return pipeline._pipeline_action_for_outcome(step, input_value["outcome"])  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/policy_engine/pipeline_executor.py#L701
    if input_value["function"] == "extract_error_message":
        return pipeline._extract_error_message(failure_exception(input_value["failure"]))  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/policy_engine/pipeline_executor.py#L718
    if input_value["function"] == "append_guardrail_information":
        data = _FIELDS.validate_python(input_value["data"])
        entries = _RECORDS.validate_python(input_value["entries"])
        pipeline._append_guardrail_information(data, entries)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/policy_engine/pipeline_executor.py#L676
        return _JSON.validate_python(data)
    if input_value["function"] == "carry_guardrail_information":
        working = _FIELDS.validate_python(input_value["working"])
        request = _FIELDS.validate_python(input_value["request"])
        pipeline._carry_working_guardrail_information(working, request)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/policy_engine/pipeline_executor.py#L690
        return _JSON.validate_python(request)
    return execute_steps(input_value)
