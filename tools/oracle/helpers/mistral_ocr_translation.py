import asyncio
from typing import ClassVar, Final, Literal, Protocol, cast

from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.base_llm.ocr.transformation import OCRResponse
from litellm.llms.mistral.ocr.guardrail_translation import OCRHandler
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

Fields = dict[str, JsonValue]
JSON: Final = TypeAdapter(JsonValue)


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


class Fixture(
    cast("type[CustomGuardrail]", CustomGuardrail)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/custom_guardrail.py#L180-L210
):
    # ast-grep-ignore: no-long-names
    records_own_guardrail_information: ClassVar[bool] = True
    replacements: list[str]

    def __init__(self, replacements: list[str]) -> None:
        self.replacements = replacements

    @override
    async def apply_guardrail(  # pyright: ignore[reportIncompatibleMethodOverride]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/custom_guardrail.py#L1312-L1318
        self,
        inputs: GuardInputs,
        request_data: Fields,
        input_type: Literal["request", "response"],
        logging_obj: Logging | None = None,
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
    handler = OCRHandler()
    guard = Fixture(input_value["texts"])
    return asyncio.run(translate(input_value, handler, guard))
