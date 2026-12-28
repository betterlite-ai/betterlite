import asyncio
from typing import Literal, Protocol, TypedDict, runtime_checkable

from litellm.proxy.guardrails.guardrail_hooks.decision_model import DecisionModelGuardrail
from litellm.router import Router
from litellm.types.decisions import (
    OpenAIDecisionResponse,
    OpenAIDecisionUsage,
    OpenAIPredicateAnswer,
)
from litellm.types.proxy.guardrails.guardrail_hooks.decision_model import DecisionModelCheck
from pydantic import ConfigDict, JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

Side = Literal["request", "response"]


class Check(TypedDict):
    name: str
    instructions: str
    action: Literal["block", "log"]


class Case(TypedDict):
    input_type: Side
    texts: list[str]
    max_input_chars: int
    unreachable_fallback: Literal["fail_open", "fail_closed"]
    checks: list[Check]
    replies: dict[str, dict[str, float] | None]


class Inputs(TypedDict):
    texts: list[str]


@runtime_checkable
class Applier(Protocol):
    async def apply_guardrail(
        self, inputs: Inputs, request_data: dict[str, JsonValue], input_type: Side
    ) -> Inputs: ...


class Record(TypedDict):
    guardrail_status: str
    guardrail_provider: str
    guardrail_response: JsonValue


class Question(TypedDict):
    type: Literal["predicate"]
    name: str
    instructions: str


class Call(TypedDict):
    input: str
    model: str
    num_retries: int
    timeout: float
    fallbacks: list[str]
    questions: list[Question]


class Output(TypedDict):
    status: int
    detail: JsonValue
    texts: list[str] | None
    records: list[Record]
    calls: list[Call]


class ScriptedRouter(Router):
    def __init__(self, case: Case) -> None:
        self.replies = case["replies"]
        self.sent: list[Call] = []
        self.adecisions = self.respond

    def __call__(self) -> Router:
        return self

    @override
    def resolved_litellm_models(
        self, model_name: str, team_id: str | None = None
    ) -> tuple[str, ...]:
        if model_name == "judge" and team_id is None:
            return ("openai/gpt-4o",)
        return ()

    async def respond(self, **kwargs: JsonValue) -> OpenAIDecisionResponse:
        call = TypeAdapter(Call).validate_python(kwargs)
        self.sent.append(call)
        probabilities = self.replies[call["input"]]
        if probabilities is None:
            raise TimeoutError("offline")
        answers = tuple(
            OpenAIPredicateAnswer(name=name, probability=value)
            for name, value in probabilities.items()
        )
        return OpenAIDecisionResponse(
            model=call["model"],
            answers=answers,
            usage=OpenAIDecisionUsage(input_tokens=1, output_tokens=1, total_tokens=2),
        )


def run(input_value: Case) -> JsonValue:
    router = ScriptedRouter(input_value)
    guardrail = DecisionModelGuardrail(
        guardrail_name="screen",
        decision_model="judge",
        checks=[DecisionModelCheck(**check) for check in input_value["checks"]],
        unreachable_fallback=input_value["unreachable_fallback"],
        max_input_chars=input_value["max_input_chars"],
        timeout=2.5,
        router_provider=router,
    )
    applier = TypeAdapter[Applier](
        Applier, config=ConfigDict(arbitrary_types_allowed=True)
    ).validate_python(guardrail)
    data: dict[str, JsonValue] = {}
    inputs: Inputs = {"texts": input_value["texts"]}
    status = 200
    detail: JsonValue = None
    texts: list[str] | None = None
    try:
        result = asyncio.run(applier.apply_guardrail(inputs, data, input_value["input_type"]))
        texts = result["texts"]
    except HTTPException as error:
        status = error.status_code
        detail = error.detail
    metadata = TypeAdapter(dict[str, list[Record]]).validate_python(data["metadata"])
    output: Output = {
        "status": status,
        "detail": detail,
        "texts": texts,
        "records": metadata["standard_logging_guardrail_information"],
        "calls": router.sent,
    }
    return TypeAdapter(JsonValue).validate_python(output)
