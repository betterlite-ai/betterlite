import asyncio
import contextlib
import io
import time
from collections.abc import Awaitable, Mapping, Sequence
from datetime import UTC, datetime, tzinfo
from functools import partial
from typing import ClassVar, Literal, Protocol, Self, cast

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
from litellm.types.llms.openai import OpenAIFileObject, OpenAIFilesPurpose
from litellm.types.utils import ExtractedFileData, LiteLLMBatch
from opentelemetry.trace import Span
from pydantic import BaseModel, JsonValue
from typing_extensions import override

import executed_batch_runner_models as models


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


class ScriptedMethod(Protocol):
    def __call__(self, **params: JsonValue) -> Awaitable[BaseModel]: ...


class Scripted:
    def __init__(self, script: models.Script, events: list[JsonValue]) -> None:
        self._script = script
        self._events = events
        self.batch = script.batch

    def __getattr__(self, name: str) -> ScriptedMethod:
        if name not in {"acompletion", "aembedding"}:
            raise AttributeError(name)
        return partial(self.answer, name)

    def _record(self, event: Mapping[str, JsonValue | Sequence[str]]) -> None:
        normalized = models.JSON.validate_python(event)
        self._events.append(normalized)

    async def download_file(self, storage_url: str) -> bytes:
        self._record({"event": "download", "storage_url": storage_url})
        return self._script.content.encode()

    async def load_batch(self, unified_batch_id: str) -> LiteLLMBatch | None:
        self._record({"event": "load_batch", "batch_id": unified_batch_id})
        return self.batch

    async def load_status(self, unified_batch_id: str) -> str | None:
        self._record({"event": "load_status", "batch_id": unified_batch_id})
        return None if self.batch is None else self.batch.status

    async def compare_and_set(
        self, batch: LiteLLMBatch, unchanged: models.Unchanged, updated_by: str | None
    ) -> bool:
        rebuilt: dict[str, JsonValue] = {"status": unchanged["status"]}
        if "updated_at" in unchanged:
            bound = unchanged["updated_at"]
            rebuilt["updated_at"] = {"lt": bound["lt"].isoformat()}
        self._record(
            {
                "event": "compare_and_set",
                "unchanged": rebuilt,
                "updated_by": updated_by,
                "batch": models.JSON.validate_json(batch.model_dump_json()),
            }
        )
        stored = self._script.cas.pop(0) if self._script.cas else False
        if stored:
            self.batch = batch
        return stored

    def get_unified_batch_id(self, batch_id: str, model_id: str) -> str:
        event = {
            "event": "unified_batch_id",
            "batch_id": models.BATCH_ID.sub("litellm_batch_<hex>", batch_id),
            "model_id": model_id,
        }
        self._record(event)
        return self._script.unified_batch_id

    async def get_unified_file_id(
        self, file_id: str, litellm_parent_otel_span: Span | None = None
    ) -> LiteLLM_ManagedFileTable | None:
        del litellm_parent_otel_span
        stored = LiteLLM_ManagedFileTable(
            unified_file_id=file_id,
            model_mappings={},
            flat_model_file_ids=[],
            storage_backend="litellm_db",
            storage_url="s3://bucket/input.jsonl",
        )
        self._record({"event": "load_file", "file_id": file_id})
        return stored

    async def store_unified_object_id(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L157-L168
        self,
        unified_object_id: str,
        file_object: LiteLLMBatch,
        litellm_parent_otel_span: Span | None,
        model_object_id: str,
        file_purpose: Literal["batch", "fine-tune", "response"],
        user_api_key_dict: UserAPIKeyAuth,
        request_tags: Sequence[str] | None = None,
        persist_attribution: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L157-L168
        batch_processed: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L157-L168
    ) -> None:
        del litellm_parent_otel_span, persist_attribution, batch_processed
        self.batch = file_object
        stored_event = {
            "event": "store",
            "unified_object_id": unified_object_id,
            "model_object_id": models.BATCH_ID.sub("litellm_batch_<hex>", model_object_id),
            "file_purpose": file_purpose,
            "request_tags": None if request_tags is None else list(request_tags),
            "user_id": user_api_key_dict.user_id,
        }
        self._record(stored_event)

    def get_model_ids(self, model_name: str) -> list[str]:
        self._record({"event": "model_ids", "model_name": model_name})
        return []

    async def answer(self, method: str, **params: JsonValue) -> BaseModel:
        self._record({"event": "router", "method": method, "params": params})
        found = self._script.answers.pop(0) if self._script.answers else None
        if found is None:
            raise RuntimeError("the provider refused this row")
        return models.Answer.model_validate(found)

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
        if filename is None:
            raise ValueError("uploaded file data needs a filename")
        lines: list[JsonValue] = [
            models.JSON.validate_json(models.REQUEST_ID.sub(r"\1<hex>", raw))
            for raw in content.decode().splitlines()
        ]
        self._record(
            {
                "event": "upload",
                "filename": models.BATCH_ID.sub("litellm_batch_<hex>", filename),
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


async def answer(request: models.Input, events: list[JsonValue]) -> JsonValue:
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
    operation_kind = str(operation.op)
    match operation_kind:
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
            return {"op": "created", "batch": models.JSON.validate_json(batch.model_dump_json())}
        case "cancel":
            if operation.batch_id is None:
                raise ValueError("cancel needs its batch id")
            cancelled = await runner.cancel(operation.batch_id, operation.principal)
            cancelled_value = models.JSON.validate_json(cancelled.model_dump_json())
            return {"op": "cancelled", "batch": cancelled_value}
        case "fail_abandoned":
            if operation.batch is None:
                raise ValueError("fail_abandoned needs its batch")
            failed = await runner.fail_abandoned(operation.batch, operation.principal)
            return {"op": "failed", "batch": models.JSON.validate_json(failed.model_dump_json())}
        case _:
            raise AssertionError(f"unknown operation: {operation_kind}")


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    request = models.Input.model_validate(input_value)
    events: list[JsonValue] = []
    result: JsonValue
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            result = asyncio.run(answer(request, events))
    except Exception as error:
        if type(error).__name__ != "ProxyException":
            raise
        proxy_error = cast(models.ProxyExceptionFields, error).to_dict()  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325-L4360
        result = {
            "op": "raised",
            "code": proxy_error["code"],
            "type": proxy_error["type"],
            "message": proxy_error["message"],
            "param": proxy_error["param"],
        }
    return {"result": result, "events": events}
