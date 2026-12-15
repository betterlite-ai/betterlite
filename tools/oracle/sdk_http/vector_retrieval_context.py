import asyncio
import json
import logging
from collections.abc import Callable
from typing import Literal, Protocol, cast

import litellm
import litellm.vector_stores
import openai
from litellm.caching.dual_cache import DualCache
from litellm.exceptions import BadRequestError
from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.integrations.custom_logger import CustomLogger
from litellm.integrations.vector_store_integrations.vector_store_pre_call_hook import (
    ProxyRuntime,
    VectorStorePreCallHook,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.router import Router as LiteRouter
from litellm.types.guardrails import GuardrailEventHooks
from litellm.types.prompts.init_prompts import PromptSpec
from litellm.types.vector_stores import VectorStoreSearchFailureMode
from litellm.vector_stores import VectorStoreRegistry
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter
from typing_extensions import override

from openai_chat import Failure, project_failure


class Strict(BaseModel):
    model_config = ConfigDict(extra="forbid")


class Prompt(Strict):
    model: str
    messages: list[dict[str, JsonValue]]
    non_default_params: dict[str, JsonValue]


class Options(Strict):
    tools: list[dict[str, JsonValue]] | None = None
    prompt_id: str | None = None
    prompt_spec: PromptSpec | None = None
    prompt_variables: dict[str, JsonValue] | None = None
    prompt_label: str | None = None
    prompt_version: int | None = None
    ignore_prompt_manager_model: bool | None = False
    ignore_optional: bool | None = Field(
        default=False, alias="ignore_prompt_manager_optional_params"
    )
    dynamic_callback_params: dict[str, JsonValue] = Field(default_factory=dict)


class Store(Strict):
    vector_store_id: str
    custom_llm_provider: str | None = None
    litellm_params: dict[str, JsonValue] | None = None

    def record(self, base: str) -> dict[str, JsonValue]:
        params: dict[str, JsonValue] = {}
        if self.litellm_params is not None:
            params.update(self.litellm_params)
        params.update({"api_base": base, "api_key": "sk-vector"})
        return {
            "vector_store_id": self.vector_store_id,
            "custom_llm_provider": self.custom_llm_provider,
            "litellm_params": params,
        }


class Run(Strict):
    prompt: Prompt
    options: Options = Field(default_factory=Options)
    stores: list[Store] | None = None
    litellm_params: JsonValue = None
    mode: str | None = None
    router: bool = False
    guardrails: Literal["off", "mask", "block", "own_block"] = "off"


class Call(Strict):
    runs: list[Run]


class StoreFailure(Strict):
    vector_store_id: str
    custom_llm_provider: str | None
    error: str


class Details(Strict):
    model_call_details: dict[str, JsonValue | tuple[dict[str, JsonValue], ...]] = Field(
        default_factory=dict
    )
    diagnostics: list[str] = Field(default_factory=list)


class Observation(Strict):
    prompt: Prompt | None
    tools: list[dict[str, JsonValue]] | None
    log: Details
    routed_metadata: list[JsonValue]
    scans: list[tuple[str, str]]
    failure: Failure | None


class Context(Strict):
    role: str
    content: str


class Mask(
    cast("type[CustomGuardrail]", CustomGuardrail)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/custom_guardrail.py#L190-L210
):
    def __init__(self, name: str, seen: Observation, mode: str) -> None:
        CustomGuardrail.__init__(  # type: ignore[misc]  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/custom_guardrail.py#L190-L210
            self,
            guardrail_name=name,
            event_hook=GuardrailEventHooks.pre_call,
            default_on=name != "disabled",
        )
        self.label = name
        self.seen = seen
        self.block = mode in {"block", "own_block"}

    @override
    async def async_pre_call_hook(
        self,
        user_api_key_dict: UserAPIKeyAuth,
        cache: DualCache,
        data: dict[str, JsonValue],
        call_type: str,
    ) -> dict[str, JsonValue]:
        del user_api_key_dict, cache, call_type
        messages = TypeAdapter(list[Context]).validate_python(data["messages"])
        text = messages[0].content
        self.seen.scans.append((self.label, text))
        if self.label == "mask_a":
            return {"messages": [{"role": "user", "content": text + "masked"}]}
        if self.block:
            body: dict[str, JsonValue] = {
                "type": "guardrail_intervention", "param": None, "code": "guardrail_blocked"
            }
            raise BadRequestError(
                message="blocked", model="gpt-4o", llm_provider="openai", body=body
            )
        if "\n\nb\n" in text:
            return {"messages": []}
        duplicate: list[JsonValue] = [{"role": "user", "content": text}]
        return {"messages": duplicate * 2}


class Search(Protocol):
    async def asearch(self, **kwargs: JsonValue) -> JsonValue: ...


class Router:
    def __init__(self, seen: Observation) -> None:
        self.seen = seen

    async def avector_store_search(self, **kwargs: JsonValue) -> JsonValue:
        self.seen.routed_metadata.append(kwargs["metadata"])
        sdk = cast(Search, litellm.vector_stores)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/vector_stores/main.py#L286
        return await sdk.asearch(**kwargs)


class Runtime(ProxyRuntime):
    def __init__(self, router: Router | None) -> None:
        self.router = router

    @override
    def llm_router(self) -> LiteRouter | None:
        return cast(LiteRouter | None, self.router)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/vector_store_integrations/vector_store_pre_call_hook.py#L70

    @override
    def prisma_client(self) -> None:
        return None


class Method(Protocol):
    async def __call__(
        self, **kwargs: JsonValue | Details | PromptSpec | list[dict[str, JsonValue]]
    ) -> tuple[str, list[dict[str, JsonValue]], dict[str, JsonValue]]: ...


class Globals(Protocol):
    callbacks: list[CustomLogger]
    vector_store_registry: VectorStoreRegistry | None


class Capture(logging.Handler):
    def __init__(self, seen: Observation) -> None:
        super().__init__()
        self.seen = seen

    @override
    def emit(self, record: logging.LogRecord) -> None:
        if record.filename != "vector_store_pre_call_hook.py":
            return
        message = record.getMessage()
        if message.startswith("Error in VectorStorePreCallHook"):
            message = "Error in VectorStorePreCallHook"
        self.seen.log.diagnostics.append(message)


async def invoke(run: Run, seen: Observation) -> None:
    options = run.options
    runtime = Runtime(Router(seen) if run.router else None)
    hook = VectorStorePreCallHook(runtime)
    method = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/vector_store_integrations/vector_store_pre_call_hook.py#L128
        Method,
        hook.async_get_chat_completion_prompt,  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/vector_store_integrations/vector_store_pre_call_hook.py#L128
    )
    try:
        model, messages, params = await method(
            model=run.prompt.model,
            messages=run.prompt.messages,
            non_default_params=run.prompt.non_default_params,
            prompt_id=options.prompt_id,
            prompt_variables=options.prompt_variables,
            prompt_spec=options.prompt_spec,
            dynamic_callback_params=options.dynamic_callback_params,
            litellm_logging_obj=seen.log,
            tools=seen.tools,
            prompt_version=options.prompt_version,
            prompt_label=options.prompt_label,
            ignore_prompt_manager_model=options.ignore_prompt_manager_model,
            ignore_prompt_manager_optional_params=options.ignore_optional,
        )
    except openai.BadRequestError as error:
        seen.failure = project_failure(error).failure
    else:
        seen.prompt = Prompt(model=model, messages=messages, non_default_params=params)


def configure(run: Run, base: str, seen: Observation, settings: Globals) -> None:
    registry = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/vector_stores/vector_store_registry.py#L104
        Callable[[list[dict[str, JsonValue]]], VectorStoreRegistry], VectorStoreRegistry
    )
    settings.vector_store_registry = (
        None if run.stores is None else registry([store.record(base) for store in run.stores])
    )
    if run.mode is not None:
        mode = cast(VectorStoreSearchFailureMode, run.mode)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L1519
        litellm.vector_store_search_failure_mode = mode
    settings.callbacks = []
    if run.guardrails != "off":
        settings.callbacks.append(CustomLogger())
        for name in ("disabled", "mask_a", "mask_b"):
            settings.callbacks.append(Mask(name, seen, run.guardrails))
    if run.litellm_params is not None:
        seen.log.model_call_details["litellm_params"] = run.litellm_params


async def observe(run: Run, base: str) -> Observation:
    seen = Observation(
        prompt=None, log=Details(), tools=run.options.tools, scans=[],
        routed_metadata=[], failure=None
    )
    settings = cast(Globals, litellm)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L1517
    registry = settings.vector_store_registry
    mode = litellm.vector_store_search_failure_mode
    callbacks = settings.callbacks
    logger = logging.getLogger("LiteLLM")
    level = logger.level
    capture = Capture(seen)
    logger.addHandler(capture)
    logger.setLevel(logging.DEBUG)
    try:
        configure(run, base, seen, settings)
        await invoke(run, seen)
    finally:
        logger.removeHandler(capture)
        logger.setLevel(level)
        settings.callbacks = callbacks
        settings.vector_store_registry = registry
        litellm.vector_store_search_failure_mode = mode
    if "vector_store_search_failures" in seen.log.model_call_details:
        values = seen.log.model_call_details["vector_store_search_failures"]
        for item in TypeAdapter(list[StoreFailure]).validate_python(values):
            seen.log.diagnostics = [
                line.replace(item.error, "<sdk>") for line in seen.log.diagnostics
            ]
            if seen.failure is not None:
                seen.failure.message = seen.failure.message.replace(item.error, "<sdk>")
    return seen


class VectorRetrievalContextRequest(Strict):
    vector_retrieval_context: Call

    def serialize(self, api_base: str) -> str:
        requests = self.vector_retrieval_context.runs
        with asyncio.Runner() as runner:
            runs = [runner.run(observe(run, api_base)) for run in requests]
        adapter: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)
        values = [adapter.validate_json(run.model_dump_json(by_alias=True)) for run in runs]
        payload: dict[str, JsonValue] = {"vector_retrieval_context": {"value": {"runs": values}}}
        return json.dumps(payload)
