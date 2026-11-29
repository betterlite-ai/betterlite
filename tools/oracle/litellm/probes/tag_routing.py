import asyncio
from typing import Final, Protocol

from litellm.router import Router
from litellm.types.router import ConsumedRequestTagsStamp
from pydantic import BaseModel, Field, JsonValue, TypeAdapter, ValidationError
from typing_extensions import TypedDict, override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

API_KEY = "sk-probe"
CONSUMED_REQUEST_TAGS_KEY: Final = "_consumed_request_tags"


class DeploymentInput(Strict):
    id: str
    tags: list[str] | None = None
    tag_regex: list[str] | None = None
    enable_tag_filtering: bool | None = None
    allow_fail_open: bool = False


class PolicyInput(Strict):
    enable_tag_filtering: bool | None = None
    match_any: bool = True
    routing_prefix: str = ""


class Diagnostic(Strict):
    matched_deployment: str
    matched_via: str
    matched_value: str
    request_tags: list[str]
    user_agent: str


class DiagnosticView(BaseModel):
    matched_deployment: str
    matched_via: str
    matched_value: str
    request_tags: list[str]
    user_agent: str


class Output(Strict):
    selected: list[str]
    diagnostic: Diagnostic | None


class DeploymentInfo(TypedDict):
    id: str


class RoutedDeployment(TypedDict):
    model_info: DeploymentInfo


ROUTED: Final = TypeAdapter(list[RoutedDeployment])


class MetadataBucket(TypedDict, total=False):
    tag_routing: DiagnosticView


class Buckets(TypedDict, total=False):
    metadata: MetadataBucket
    litellm_metadata: MetadataBucket


BUCKETS: Final = TypeAdapter(Buckets)


class ConsumedStampInput(TypedDict):
    model_group: str
    tags: list[str]


CONSUMED_STAMP: Final = TypeAdapter(ConsumedStampInput)
REQUEST_KWARGS: Final = TypeAdapter(dict[str, object])


class RouterView(Protocol):
    async def async_get_healthy_deployments(
        self,
        model: str,
        request_kwargs: dict[str, object],
    ) -> list[dict[str, JsonValue]] | dict[str, JsonValue]: ...


def model_entry(deployment: DeploymentInput, model: str) -> dict[str, object]:
    params: dict[str, object] = {"model": f"openai/{deployment.id}", "api_key": API_KEY}
    if deployment.tags is not None:
        params["tags"] = deployment.tags
    if deployment.tag_regex is not None:
        params["tag_regex"] = deployment.tag_regex
    info: dict[str, object] = {"id": deployment.id}
    if deployment.enable_tag_filtering is not None:
        info["enable_tag_filtering"] = deployment.enable_tag_filtering
    if deployment.allow_fail_open:
        info["allow_fail_open"] = True
    return {"model_name": model, "litellm_params": params, "model_info": info}


def consumed_stamp(value: object) -> ConsumedRequestTagsStamp | None:
    try:
        stamp = CONSUMED_STAMP.validate_python(value)
    except ValidationError:
        return None
    return ConsumedRequestTagsStamp(model_group=stamp["model_group"], tags=tuple(stamp["tags"]))


def stamped_request(request: dict[str, object]) -> dict[str, object]:
    name = "litellm_metadata" if "litellm_metadata" in request else "metadata"
    try:
        bucket = REQUEST_KWARGS.validate_python(request.get(name))
    except ValidationError:
        return request
    stamp = consumed_stamp(bucket.get(CONSUMED_REQUEST_TAGS_KEY))
    if stamp is not None:
        bucket[CONSUMED_REQUEST_TAGS_KEY] = stamp
    request[name] = bucket
    return request


def tag_diagnostic(request: dict[str, object]) -> Diagnostic | None:
    buckets = BUCKETS.validate_python(request)
    bucket = buckets.get("litellm_metadata") if "litellm_metadata" in request else buckets.get("metadata")
    if bucket is None:
        return None
    view = bucket.get("tag_routing")
    if view is None:
        return None
    return Diagnostic(
        matched_deployment=view.matched_deployment,
        matched_via=view.matched_via,
        matched_value=view.matched_value,
        request_tags=view.request_tags,
        user_agent=view.user_agent,
    )


class TagRouting(Operation):
    model: str
    deployments: list[DeploymentInput] = Field(default_factory=list)
    policy: PolicyInput = Field(default_factory=PolicyInput)
    request: dict[str, JsonValue] | None = None

    @override
    def run(self) -> Output:
        router = Router(
            model_list=[
                model_entry(deployment, self.model) for deployment in self.deployments
            ],
            enable_tag_filtering=self.policy.enable_tag_filtering or False,
            tag_filtering_match_any=self.policy.match_any,
            tag_routing_prefix=self.policy.routing_prefix,
        )
        return asyncio.run(self.route(router))

    # the router comes in through its protocol, so the call is typed without Router's bare dict parameters
    async def route(self, router: RouterView) -> Output:
        request = REQUEST_KWARGS.validate_python({} if self.request is None else self.request)
        stamped = stamped_request(request)
        try:
            deployments = await router.async_get_healthy_deployments(
                model=self.model, request_kwargs=stamped
            )
        except ValueError as failure:
            raise ProbeError("invalid_request", str(failure)) from failure
        entries: list[dict[str, JsonValue]] = (
            [deployments] if isinstance(deployments, dict) else deployments
        )
        selected = [
            entry["model_info"]["id"] for entry in ROUTED.validate_python(entries)
        ]
        return Output(selected=selected, diagnostic=tag_diagnostic(stamped))
