from typing import Final, Literal, TypedDict

from fastapi import HTTPException
from litellm.exceptions import (
    GuardrailRaisedException,
    ModifyResponseException,
    SensitiveDataRouteException,
)
from litellm.proxy.utils import ProxyLogging
from litellm.types.proxy.policy_engine.pipeline_types import (
    PipelineExecutionResult,
    PipelineStepResult,
)
from pydantic import BaseModel, JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
OBJECT: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])

Action = Literal["allow", "block", "next", "modify_response"]
Outcome = Literal["pass", "fail", "error"]


class HttpExceptionDocument(TypedDict):
    kind: Literal["http"]
    status: int
    detail: str


class GuardrailRaisedDocument(TypedDict):
    kind: Literal["guardrail_raised"]
    guardrail_name: str | None
    message: str
    status: int


class ModifyResponseDocument(TypedDict):
    kind: Literal["modify_response"]
    message: str
    model: str


class SensitiveRouteDocument(TypedDict):
    kind: Literal["sensitive_route"]
    route_to_model: str
    session_id: str


ExceptionDocument = (
    HttpExceptionDocument
    | GuardrailRaisedDocument
    | ModifyResponseDocument
    | SensitiveRouteDocument
)


class StepDocument(TypedDict):
    guardrail_name: str
    outcome: Outcome
    action_taken: Action


class ResultDocument(TypedDict):
    terminal_action: Action
    step_results: list[StepDocument]
    modified_data: dict[str, JsonValue] | None
    modify_response_message: str | None
    original_exception: ExceptionDocument | None


class Input(TypedDict):
    result: ResultDocument
    data: dict[str, JsonValue]
    policy_name: str
    original_response: JsonValue


# the exception fields read by attribute, so their Any never reaches the answer
class RaisedHttpError(BaseModel):
    status_code: int
    detail: JsonValue


class RaisedModifyResponse(BaseModel):
    message: str
    model: str
    guardrail_name: str | None
    original_response: JsonValue


def exception_for(document: ExceptionDocument | None) -> Exception | None:
    if document is None:
        return None
    match document["kind"]:
        case "http":
            return HTTPException(status_code=document["status"], detail=document["detail"])
        case "guardrail_raised":
            return GuardrailRaisedException(
                guardrail_name=document["guardrail_name"],
                message=document["message"],
                should_wrap_with_default_message=False,
                status_code=document["status"],
            )
        case "modify_response":
            return ModifyResponseException(
                message=document["message"], model=document["model"], request_data={}  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/exceptions.py#L1218
            )
        case "sensitive_route":
            return SensitiveDataRouteException(
                route_to_model=document["route_to_model"],
                session_id=document["session_id"],
            )


def pipeline_result(document: ResultDocument) -> PipelineExecutionResult:
    steps = [
        PipelineStepResult(
            guardrail_name=step["guardrail_name"],
            outcome=step["outcome"],
            action_taken=step["action_taken"],
        )
        for step in document["step_results"]
    ]
    return PipelineExecutionResult(
        terminal_action=document["terminal_action"],
        step_results=steps,
        modified_data=document["modified_data"],
        modify_response_message=document["modify_response_message"],
        original_exception=exception_for(document["original_exception"]),
    )


def detail_value(detail: JsonValue) -> JsonValue:
    match detail:
        case str() as text:
            try:
                parsed: JsonValue = OBJECT.validate_json(text)
            except ValueError:
                return detail
            return parsed
        case bool() | int() | float() | None | dict() | list():
            return detail


def run(input_value: Input) -> JsonValue:
    data = input_value["data"]
    result = pipeline_result(input_value["result"])
    raised: JsonValue = None
    try:
        ProxyLogging._handle_pipeline_result(result=result, data=data, policy_name=input_value["policy_name"], original_response=input_value["original_response"])  # type: ignore[arg-type]  # noqa: E501, SLF001  # pyright: ignore[reportArgumentType, reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L2240-L2317
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L2305
        seen = RaisedHttpError.model_validate(error, from_attributes=True)
        raised = JSON.validate_python(
            {"type": "http", "status_code": seen.status_code, "detail": detail_value(seen.detail)}  # type: ignore[misc]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L2305
        )
    except GuardrailRaisedException as error:
        raised = JSON.validate_python(
            {"type": "guardrail_raised", "message": error.message, "status_code": error.status_code}  # type: ignore[misc]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/exceptions.py#L1091-L1104
        )
    except ModifyResponseException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/exceptions.py#L1201
        modified = RaisedModifyResponse.model_validate(error, from_attributes=True)
        raised = JSON.validate_python(
            {  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/exceptions.py#L1201
                "type": "modify_response",
                "message": modified.message,
                "model": modified.model,
                "guardrail_name": modified.guardrail_name,
                "original_response": modified.original_response,
            }
        )
    return JSON.validate_python({"data": data, "raised": raised})  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L2240-L2317
