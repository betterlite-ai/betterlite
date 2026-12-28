import base64
import io
from typing import BinaryIO, Final, Literal, Protocol, TypedDict, cast

from litellm.proxy._types import ProxyException
from litellm.proxy.openai_files_endpoints import files_endpoints
from litellm.proxy.openai_files_endpoints.files_endpoints import _validate_passthrough_upload  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/openai_files_endpoints/files_endpoints.py#L227-L289
from litellm.router import Router
from litellm.types.router import DeploymentTypedDict
from pydantic import JsonValue
from typing_extensions import override

from file_upload_validation import exception_answer
from fine_tuning_provider_config import Input as SettingsInput
from fine_tuning_provider_config import settings_steps


class Files(Protocol):
    def set_files_config(self, config: JsonValue) -> None: ...

    def get_files_provider_config(self, custom_llm_provider: str) -> JsonValue: ...

    def get_first_json_object(self, file_source: bytes | BinaryIO) -> JsonValue: ...

    def get_model_from_json_obj(self, json_object: dict[str, JsonValue]) -> JsonValue: ...


FILES: Final = cast(Files, files_endpoints)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/openai_files_endpoints/files_endpoints.py#L181-L363


class Deployments(TypedDict):
    credentials: dict[str, dict[str, JsonValue]]
    model_infos: dict[str, list[dict[str, JsonValue]]]


class SettingsCall(SettingsInput):
    function: Literal["settings"]


class PassthroughCall(TypedDict):
    function: Literal["passthrough"]
    purpose: str
    target_model_names: list[str]
    model: str | None
    target_storage: str | None
    team_id: str | None
    router: Deployments | None


class FirstRecordCall(TypedDict):
    function: Literal["first_record"]
    content: str
    stream: bool


Input = SettingsCall | PassthroughCall | FirstRecordCall


class DeploymentRouter(Router):
    def __init__(self, script: Deployments) -> None:
        # the base router reads back the overrides below while it initializes
        self.script: Deployments = script
        super().__init__(model_list=[])  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L774

    @override
    def get_deployment_credentials_with_provider(  # ast-grep-ignore: no-long-names
        self, model_id: str, team_id: str | None = None
    ) -> dict[str, JsonValue] | None:
        del team_id
        return self.script["credentials"].get(model_id)

    @override
    def get_model_list(
        self, model_name: str | None = None, team_id: str | None = None
    ) -> list[DeploymentTypedDict] | None:
        del team_id
        infos = None if model_name is None else self.script["model_infos"].get(model_name)
        if infos is None:
            return None
        rows: list[JsonValue] = [{"model_info": info} for info in infos]
        return cast("list[DeploymentTypedDict]", rows)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L12041-L12043


def passthrough(call: PassthroughCall) -> JsonValue:
    script = call["router"]
    router = None if script is None else DeploymentRouter(script)
    try:
        _validate_passthrough_upload(
            purpose=call["purpose"],
            target_model_names=call["target_model_names"],
            model=call["model"],
            target_storage=call["target_storage"],
            llm_router=router,
            team_id=call["team_id"],
        )
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return exception_answer(error)
    return None


def first_record(call: FirstRecordCall) -> JsonValue:
    content = base64.b64decode(call["content"])
    record = FILES.get_first_json_object(io.BytesIO(content) if call["stream"] else content)
    model: JsonValue = None
    match record:
        case dict():
            model = FILES.get_model_from_json_obj(record)
        case None | bool() | int() | float() | str() | list():
            model = None
    return {"record": record, "model": model}


def run(input_value: Input) -> JsonValue:
    if input_value["function"] == "settings":
        return settings_steps(input_value, FILES.set_files_config, FILES.get_files_provider_config)
    if input_value["function"] == "passthrough":
        return passthrough(input_value)
    return first_record(input_value)
