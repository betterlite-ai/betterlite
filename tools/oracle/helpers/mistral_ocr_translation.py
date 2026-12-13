import asyncio
from typing import Final, Literal, Protocol, TypedDict

from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.llms.base_llm.ocr.transformation import OCRResponse
from litellm.llms.mistral.ocr.guardrail_translation import OCRHandler
from pydantic import JsonValue, TypeAdapter

Fields = dict[str, JsonValue]
JSON: Final = TypeAdapter(JsonValue)
GUARDRAIL_CLASS: Final = TypeAdapter(type[CustomGuardrail])
GUARDRAIL_BASE: Final = type(CustomGuardrail(guardrail_name=None))


class Input(TypedDict):
    data: Fields
    user: Fields | None
    response: Fields | None
    texts: list[str]


class GuardInputs(TypedDict, total=False):
    texts: list[str]
    model: str


class Handler(Protocol):
    async def process_input_messages(
        self, data: Fields, guardrail_to_apply: CustomGuardrail
    ) -> None: ...

    async def process_output_response(
        self,
        response: OCRResponse,
        guardrail_to_apply: CustomGuardrail,
        *,
        request_data: Fields,
        user_api_key_dict: Fields | None,
    ) -> OCRResponse: ...


class Recording(Protocol):
    replacements: list[str]


async def recording_apply(
    self: Recording,
    inputs: GuardInputs,
    request_data: Fields,
    input_type: Literal["request", "response"],
    **_call: JsonValue,
) -> GuardInputs:
    observed: dict[str, JsonValue] = {}
    texts = inputs.get("texts")
    if texts is not None:
        observed["texts"] = JSON.validate_python(texts)
    model = inputs.get("model")
    if model is not None:
        observed["model"] = model
    seen: list[JsonValue] = [input_type, observed]
    request_data["seen"] = JSON.validate_python(seen)
    return {"texts": self.replacements}


def replacements_guardrail(replacements: list[str]) -> CustomGuardrail:
    members = {
        "apply_guardrail": recording_apply,
        "records_own_guardrail_information": True,
        "replacements": replacements,
    }
    guardrail_class = GUARDRAIL_CLASS.validate_python(
        type("Fixture", (GUARDRAIL_BASE,), members)
    )
    return guardrail_class(guardrail_name="fixture")


async def translate(call: Input, handler: Handler, guard: CustomGuardrail) -> list[JsonValue]:
    data = call["data"]
    if call["response"] is None:
        await handler.process_input_messages(data, guard)
        return [data, None]
    response = TypeAdapter(OCRResponse).validate_python(call["response"])
    result = await handler.process_output_response(
        response, guard, request_data=data, user_api_key_dict=call["user"]
    )
    checked = TypeAdapter(JsonValue).validate_json(result.model_dump_json(exclude_unset=True))
    return [data, checked]


def run(input_value: Input) -> JsonValue:
    guard = replacements_guardrail(input_value["texts"])
    return asyncio.run(translate(input_value, OCRHandler(), guard))
