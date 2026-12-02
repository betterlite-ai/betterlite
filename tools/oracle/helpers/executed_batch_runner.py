from __future__ import annotations

import asyncio
import contextlib
import io
import re
import time
from collections.abc import Sequence
from datetime import UTC, datetime, tzinfo
from functools import partial
from typing import ClassVar, Final, Literal, Self, TypedDict, assert_never, cast

from litellm.llms.base_llm.files.storage_backend import BaseFileStorageBackend
from litellm.models.managed_files import LiteLLM_ManagedFileTable
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.batches_endpoints import litellm_executed_batches as executed_batches
from litellm.proxy.batches_endpoints.litellm_executed_batches import (
    ManagedBatchStore,
    _ResultFileUploader,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L175-L185
)
from litellm.proxy.utils import PrismaClient, ProxyLogging
from litellm.repositories.managed_batch_repository import ManagedBatchRepository
from litellm.router import Router
from litellm.types.llms.openai import (
    LiteLLMBatchCreateRequest,
    OpenAIFileObject,
    OpenAIFilesPurpose,
)
from litellm.types.utils import ExtractedFileData, LiteLLMBatch
from opentelemetry.trace import Span
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter
from typing_extensions import NotRequired, override

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
REQUEST_ID: Final = re.compile(r"(batch_req_|req_)[0-9a-f]{24}")
BATCH_ID: Final = re.compile("litellm_batch_[0-9a-f]{32}")


class Operation(BaseModel):
    model_config = ConfigDict(extra="forbid")

    op: Literal["create", "cancel", "fail_abandoned"]
    principal: UserAPIKeyAuth
    request: LiteLLMBatchCreateRequest | None = None
    input_file_id: str | None = None
    model: str | None = None
    provider: str | None = None
    request_tags: list[str] | None = None
    batch_id: str | None = None
    batch: LiteLLMBatch | None = None


class Script(BaseModel):
    model_config = ConfigDict(extra="forbid", protected_namespaces=())

    content: str = ""
    wall: list[float] = []
    utc_now: str = "2026-11-17T12:00:00+00:00"
    unified_batch_id: str = "litellm_batch_unified"
    batch: LiteLLMBatch | None = None
    cas: list[bool] = []
    answers: list[dict[str, JsonValue] | None] = []
    uploads: list[str] = []
    completion_window_seconds: int = 86400


class Input(BaseModel):
    model_config = ConfigDict(extra="forbid")

    operation: Operation
    script: Script = Script()


class UpdatedBefore(TypedDict):
    lt: datetime


class Unchanged(TypedDict):
    status: str
    updated_at: NotRequired[UpdatedBefore]


class Answer(BaseModel):
    model_config = ConfigDict(extra="allow")


class FrozenDatetime(datetime):
    instant: ClassVar[datetime] = datetime.fromtimestamp(0, UTC)

    @classmethod
    @override
    def now(cls, tz: tzinfo | None = None) -> Self:
        return cls.fromtimestamp(cls.instant.timestamp(), tz)


class ScriptedClock:
    def __init__(self, wall: list[float]) -> None:
        self._wall = list(wall)

    def __call__(self) -> float:
        if len(self._wall) > 1:
            return self._wall.pop(0)
        return next(iter(self._wall), 0.0)


class Scripted:
    def __init__(self, script: Script, events: list[JsonValue]) -> None:
        self._script = script
        self._events = events
        self.batch = script.batch

    def __getattr__(self, name: str) -> RouterCallable:
        if name not in {"acompletion", "aembedding"}:
            raise AttributeError(name)
        return RouterCallable(self, name)

    async def download_file(self, storage_url: str) -> bytes:
        self._events.append({"event": "download", "storage_url": storage_url})
        return self._script.content.encode()

    async def load_batch(self, unified_batch_id: str) -> LiteLLMBatch | None:
        self._events.append({"event": "load_batch", "batch_id": unified_batch_id})
        return self.batch

    async def load_status(self, unified_batch_id: str) -> str | None:
        self._events.append({"event": "load_status", "batch_id": unified_batch_id})
        return None if self.batch is None else self.batch.status

    async def compare_and_set(
        self, batch: LiteLLMBatch, unchanged: Unchanged, updated_by: str | None
    ) -> bool:
        rebuilt: dict[str, JsonValue] = {"status": unchanged["status"]}
        if "updated_at" in unchanged:
            bound = unchanged["updated_at"]
            rebuilt["updated_at"] = {"lt": bound["lt"].isoformat()}
        self._events.append(
            {
                "event": "compare_and_set",
                "unchanged": rebuilt,
                "updated_by": updated_by,
                "batch": JSON.validate_json(batch.model_dump_json()),
            }
        )
        stored = self._script.cas.pop(0) if self._script.cas else False
        if stored:
            self.batch = batch
        return stored

    def get_unified_batch_id(self, batch_id: str, model_id: str) -> str:
        self._events.append(
            {
                "event": "unified_batch_id",
                "batch_id": BATCH_ID.sub("litellm_batch_<hex>", batch_id),
                "model_id": model_id,
            }
        )
        return self._script.unified_batch_id

    async def get_unified_file_id(
        self, file_id: str, litellm_parent_otel_span: Span | None = None
    ) -> LiteLLM_ManagedFileTable | None:
        del litellm_parent_otel_span
        self._events.append({"event": "load_file", "file_id": file_id})
        return LiteLLM_ManagedFileTable(
            unified_file_id=file_id,
            model_mappings={},
            flat_model_file_ids=[],
            storage_backend="litellm_db",
            storage_url="s3://bucket/input.jsonl",
        )

    async def store_unified_object_id(  # noqa: FBT001, FBT002, PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L157-L168
        self,
        unified_object_id: str,
        file_object: LiteLLMBatch,
        litellm_parent_otel_span: Span | None,
        model_object_id: str,
        file_purpose: Literal["batch", "fine-tune", "response"],
        user_api_key_dict: UserAPIKeyAuth,
        request_tags: Sequence[str] | None = None,
        persist_attribution: bool = False,
        batch_processed: bool = False,
    ) -> None:
        del litellm_parent_otel_span, persist_attribution, batch_processed
        self._events.append(
            {
                "event": "store",
                "unified_object_id": unified_object_id,
                "model_object_id": BATCH_ID.sub("litellm_batch_<hex>", model_object_id),
                "file_purpose": file_purpose,
                "request_tags": None if request_tags is None else list(request_tags),
                "user_id": user_api_key_dict.user_id,
            }
        )
        self.batch = file_object

    def get_model_ids(self, model_name: str) -> list[str]:
        self._events.append({"event": "model_ids", "model_name": model_name})
        return []

    def answer(self, method: str, params: dict[str, JsonValue]) -> BaseModel:
        self._events.append({"event": "router", "method": method, "params": params})
        found = self._script.answers.pop(0) if self._script.answers else None
        if found is None:
            raise RuntimeError("the provider refused this row")
        return Answer.model_validate(found)

    async def __call__(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L175-L185
        self,
        file_data: ExtractedFileData,
        target_storage: str,
        target_model_names: Sequence[str],
        purpose: OpenAIFilesPurpose,
        proxy_logging_obj: ProxyLogging,
        user_api_key_dict: UserAPIKeyAuth,
        prisma_client: PrismaClient | None = None,
    ) -> OpenAIFileObject:
        del proxy_logging_obj, prisma_client, purpose
        filename = file_data["filename"]
        content = file_data["content"]
        if filename is None or content is None:
            raise ValueError("uploaded file data needs a filename and content")
        lines: list[JsonValue] = [
            JSON.validate_json(REQUEST_ID.sub(r"\1<hex>", raw))
            for raw in content.decode().splitlines()
        ]
        self._events.append(
            {
                "event": "upload",
                "filename": BATCH_ID.sub("litellm_batch_<hex>", filename),
                "target_storage": target_storage,
                "target_model_names": list(target_model_names),
                "lines": lines,
                "user_id": user_api_key_dict.user_id,
            }
        )
        return OpenAIFileObject(
            id=self._script.uploads.pop(0),
            bytes=len(content),
            created_at=0,
            filename=filename,
            object="file",
            purpose="batch_output",
        )

    def storage_backend(
        self, backend_type: str, prisma_client: PrismaClient | None = None
    ) -> BaseFileStorageBackend:
        del backend_type, prisma_client
        return cast(BaseFileStorageBackend, self)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L172-L172


class RouterCallable:
    def __init__(self, scripted: Scripted, method: str) -> None:
        self._scripted = scripted
        self._method = method

    async def __call__(self, **params: JsonValue) -> BaseModel:
        return self._scripted.answer(self._method, params)


async def answer(request: Input, events: list[JsonValue]) -> JsonValue:
    script = request.script
    operation = request.operation
    scripted = Scripted(script, events)
    time.time = ScriptedClock(script.wall)
    time.monotonic = partial(float, 0.0)
    executed_batches.datetime = FrozenDatetime  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L387-L390
    FrozenDatetime.instant = datetime.fromisoformat(script.utc_now)
    runner = executed_batches.LiteLLMExecutedBatchRunner(
        llm_router=cast(Router, scripted),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L414-L414
        prisma_client=cast(PrismaClient, None),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L415-L415
        managed_files=cast(ManagedBatchStore, scripted),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L416-L416
        batches=cast(ManagedBatchRepository, scripted),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L417-L417
        proxy_logging_obj=cast(ProxyLogging, None),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L418-L418
        general_settings={},
        concurrency=1,
        heartbeat_seconds=30.0,
        completion_window_seconds=script.completion_window_seconds,
        storage_backend_factory=scripted.storage_backend,
        upload_result_file=cast(_ResultFileUploader, scripted),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L424-L424
    )
    match operation.op:
        case "create":
            if (
                operation.request is None
                or operation.input_file_id is None
                or operation.model is None
                or operation.provider is None
            ):
                raise ValueError("create needs its request, input file, model and provider")
            batch = await runner.create(
                operation.request,
                operation.input_file_id,
                operation.model,
                operation.provider,
                operation.principal,
                operation.request_tags,
            )
            while running := executed_batches._RUNNING_BATCHES:  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L72-L72
                await asyncio.gather(*list(running))
            return {"op": "created", "batch": JSON.validate_json(batch.model_dump_json())}
        case "cancel":
            if operation.batch_id is None:
                raise ValueError("cancel needs its batch id")
            cancelled = await runner.cancel(operation.batch_id, operation.principal)
            return {"op": "cancelled", "batch": JSON.validate_json(cancelled.model_dump_json())}
        case "fail_abandoned":
            if operation.batch is None:
                raise ValueError("fail_abandoned needs its batch")
            failed = await runner.fail_abandoned(operation.batch, operation.principal)
            return {"op": "failed", "batch": JSON.validate_json(failed.model_dump_json())}
    assert_never(operation.op)


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    request = Input.model_validate(input_value)
    events: list[JsonValue] = []
    result: JsonValue
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            result = asyncio.run(answer(request, events))
    except Exception as error:
        if type(error).__name__ != "ProxyException":
            raise
        code: int | str | None = getattr(error, "code", None)
        error_type: str | None = getattr(error, "type", None)
        message: str = getattr(error, "message", str(error))
        param: str | None = getattr(error, "param", None)
        if not isinstance(code, (int, str)) or not isinstance(error_type, str):
            raise TypeError("LiteLLM proxy error fields have unexpected types")
        if not isinstance(message, str) or (param is not None and not isinstance(param, str)):
            raise TypeError("LiteLLM proxy error fields have unexpected types")
        result = {
            "op": "raised",
            "code": code,
            "type": error_type,
            "message": message,
            "param": param,
        }
    return {"result": result, "events": events}
