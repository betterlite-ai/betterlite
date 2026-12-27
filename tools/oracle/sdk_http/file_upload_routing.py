import asyncio
import io
from typing import Protocol

import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.openai_files_endpoints import files_endpoints
from litellm.proxy.openai_files_endpoints.files_endpoints import _scan_batch_upload  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/openai_files_endpoints/files_endpoints.py#L292-L329
from litellm.proxy.utils import ProxyLogging
from litellm.router import Router
from litellm.types.llms.openai import CreateFileRequest, OpenAIFileObject
from pydantic import BaseModel, ConfigDict, Field, JsonValue, ValidationError

from file_provider_write import FileArg, Purpose
from speech_call import SENTINEL


# set_files_config leaves its argument untyped, so the module answers through this typed view
class FilesSettings(Protocol):
    def set_files_config(self, config: list[JsonValue]) -> None: ...


FILES: FilesSettings = files_endpoints


class DeploymentArg(BaseModel):
    model_config = ConfigDict(extra="forbid")

    model_name: str
    model: str
    api_key: str
    api_base: str
    id: str


# a files_settings record as config.yaml writes it; $API_BASE in api_base stands for the mock
class FileSettingArg(BaseModel):
    model_config = ConfigDict(extra="forbid")

    custom_llm_provider: str
    api_key: str | None = None
    api_base: str | None = None


class UploadStep(BaseModel):
    model_config = ConfigDict(extra="forbid")

    purpose: Purpose
    file: FileArg
    target_model_names: list[str]
    model: str | None
    target_storage: str | None
    custom_llm_provider: str
    is_router_model: bool
    router_model: str | None


class ScanStep(BaseModel):
    model_config = ConfigDict(extra="forbid")

    purpose: Purpose
    passthrough: bool
    stream: bool
    guarded: bool
    content: str


class UploadKind(BaseModel):
    upload: UploadStep


class ScanKind(BaseModel):
    scan: ScanStep


class FileUploadRoutingCall(BaseModel):
    model_config = ConfigDict(extra="forbid")

    deployments: list[DeploymentArg] | None
    team_id: str | None
    files_settings: list[FileSettingArg] | None
    loadbalancing: bool | None
    steps: list[UploadKind | ScanKind]


class RouteFailure(BaseModel):
    status: int | None
    message: str
    kind: str | None = Field(serialization_alias="type")
    param: str | None


class StepOutcome(BaseModel):
    file_id: str | None
    error: RouteFailure | None


class Outcome(BaseModel):
    steps: list[StepOutcome]


class OutcomeValue(BaseModel):
    value: Outcome


class FileUploadRoutingResult(BaseModel):
    file_upload_routing: OutcomeValue


# ProxyException's fields, read off whatever the step raised
class ProxyView(BaseModel):
    model_config = ConfigDict(from_attributes=True)

    message: str
    type: str
    param: str | None
    code: str


# the HTTPException(500, detail={"error": ...}) a missing router raises
class HttpView(BaseModel):
    model_config = ConfigDict(from_attributes=True)

    status_code: int
    detail: dict[str, str]


def router(rows: list[DeploymentArg], api_base: str) -> Router:
    model_list: list[dict[str, JsonValue]] = [
        {
            "model_name": row.model_name,
            "litellm_params": {
                "model": row.model,
                "api_key": row.api_key,
                "api_base": api_base if row.api_base == SENTINEL else row.api_base,
            },
            "model_info": {"id": row.id},
        }
        for row in rows
    ]
    return Router(model_list=model_list)


def settings(record: FileSettingArg, api_base: str) -> JsonValue:
    resolved: dict[str, JsonValue] = {"custom_llm_provider": record.custom_llm_provider}
    if record.api_key is not None:
        resolved["api_key"] = record.api_key
    if record.api_base is not None:
        resolved["api_base"] = api_base if record.api_base == SENTINEL else record.api_base
    return resolved


def http_failure(error: BaseException) -> RouteFailure:
    try:
        raised = HttpView.model_validate(error, from_attributes=True)
    except ValidationError:
        return RouteFailure(status=None, message=str(error), kind=None, param=None)
    message = raised.detail["error"]
    return RouteFailure(status=raised.status_code, message=message, kind=None, param=None)


def failure(error: BaseException) -> RouteFailure:
    try:
        raised = ProxyView.model_validate(error, from_attributes=True)
    except ValidationError:
        return http_failure(error)
    return RouteFailure(
        status=int(raised.code), message=raised.message, kind=raised.type, param=raised.param
    )


async def upload(step: UploadStep, deployments: Router | None, key: UserAPIKeyAuth) -> str:
    file = (step.file.filename, step.file.content.encode(), step.file.content_type)
    created: OpenAIFileObject = await files_endpoints.route_create_file(
        llm_router=deployments,
        _create_file_request=CreateFileRequest(file=file, purpose=step.purpose),  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/llms/openai.py#L472-L493
        purpose=step.purpose,
        proxy_logging_obj=ProxyLogging(user_api_key_cache=UserApiKeyCache()),
        user_api_key_dict=key,
        target_model_names_list=step.target_model_names,
        is_router_model=step.is_router_model,
        router_model=step.router_model,
        custom_llm_provider=step.custom_llm_provider,
        model=step.model,
        target_storage=step.target_storage,
    )
    return created.id


# a guarded request names a guardrail pipeline in its metadata; a bytes upload is the content itself
async def scan(step: ScanStep, key: UserAPIKeyAuth) -> None:
    content = step.content.encode()
    pipelines: list[JsonValue] = ["case"] if step.guarded else []
    await _scan_batch_upload(
        file_source=io.BytesIO(content) if step.stream else content,
        purpose=step.purpose,
        passthrough=step.passthrough,
        request_metadata={"_guardrail_pipelines": pipelines},
        user_api_key_dict=key,
        proxy_logging_obj=ProxyLogging(user_api_key_cache=UserApiKeyCache()),
    )


async def run_step(
    step: UploadKind | ScanKind, deployments: Router | None, key: UserAPIKeyAuth
) -> StepOutcome:
    try:
        match step:
            case UploadKind():
                return StepOutcome(file_id=await upload(step.upload, deployments, key), error=None)
            case ScanKind():
                await scan(step.scan, key)
                return StepOutcome(file_id=None, error=None)
    except Exception as error:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/openai_files_endpoints/files_endpoints.py#L292-L527
        return StepOutcome(file_id=None, error=failure(error))


async def run_steps(call: FileUploadRoutingCall, api_base: str) -> list[StepOutcome]:
    if call.files_settings is not None:
        FILES.set_files_config([settings(record, api_base) for record in call.files_settings])
    litellm.enable_loadbalancing_on_batch_endpoints = call.loadbalancing
    deployments = None if call.deployments is None else router(call.deployments, api_base)
    key = UserAPIKeyAuth(team_id=call.team_id)
    return [await run_step(step, deployments, key) for step in call.steps]


class FileUploadRoutingRequest(BaseModel):
    model_config = ConfigDict(extra="forbid")

    file_upload_routing: FileUploadRoutingCall

    def serialize(self, api_base: str) -> str:
        steps = asyncio.run(run_steps(self.file_upload_routing, api_base))
        outcome = OutcomeValue(value=Outcome(steps=steps))
        result = FileUploadRoutingResult(file_upload_routing=outcome)
        return result.model_dump_json(by_alias=True)
