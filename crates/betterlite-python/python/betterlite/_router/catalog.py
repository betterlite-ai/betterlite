import inspect
import json
from collections.abc import Iterator, Mapping, Sequence
from contextlib import contextmanager
from functools import cached_property
from typing import Final, TypeAlias

from pydantic import BaseModel, JsonValue, TypeAdapter
from pydantic_core import to_json

import betterlite
from betterlite._completion.arguments import JSON_OBJECT, CallValue, messages_value
from betterlite._native import NativeError, NativeRouter, NativeRouterCatalog
from betterlite._router import settings
from betterlite._router.calls import FAILURE, Messages, native_errors, router_error
from betterlite.types import router as models
from betterlite.types.router import CatalogRow, Deployment, RetryPolicy
from betterlite.types.utils.base import InitValue


class _Attributes(BaseModel):
    num_retries: int
    max_retries: int | None = None
    timeout: float
    retry_policy: RetryPolicy | None
    fallbacks: list[JsonValue] | None
    context_window_fallbacks: list[JsonValue] | None
    routing_strategy: str | None
    allowed_fails: int
    cooldown_time: float
    retry_after: int
    model_group_alias: dict[str, str | models.RouterModelGroupAliasItem] | None
    model_group_retry_policy: dict[str, RetryPolicy] | None
    routing_strategy_args: dict[str, JsonValue] | None
    enable_tag_filtering: bool | None
    enable_weighted_failover: bool
    tag_routing_prefix: str | None


_Request: TypeAlias = Mapping[
    str, JsonValue | Mapping[str, BaseModel | JsonValue] | models.RoutingStrategy | set[str]
]
_Limit: TypeAlias = tuple[str, float, bool, list[str], list[str]]
_Rows: TypeAlias = list[dict[str, JsonValue]]
_Access: TypeAlias = dict[str, list[str]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], _Attributes]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_ACCESS: Final[TypeAdapter[_Access]] = TypeAdapter(_Access)
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
_ROW: Final[TypeAdapter[CatalogRow]] = TypeAdapter(CatalogRow)
_INFO: Final[TypeAdapter[dict[str, JsonValue] | None]] = TypeAdapter(dict[str, JsonValue] | None)
_NAMES: Final[TypeAdapter[list[str]]] = TypeAdapter(list[str])
_FOUND: Final[TypeAdapter[bool]] = TypeAdapter(bool)
_DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)
_GROUP: Final[TypeAdapter[models.ModelGroupInfo | None]] = TypeAdapter(models.ModelGroupInfo | None)
_LIMIT: Final[TypeAdapter[_Limit]] = TypeAdapter(_Limit)


def _map_selection_error(error: NativeError) -> Exception:
    failure = FAILURE.validate_json(str(error))
    if failure["type"] == "RouterRateLimitError" and "message" in failure:
        model, delay, checks, cooling, ids = _LIMIT.validate_json(failure["message"])
        return models.RouterRateLimitError(
            model, cooldown_time=delay, enable_pre_call_checks=checks,
            cooldown_list=cooling, model_ids=ids,
        )
    return router_error(error)


@contextmanager
def _selection_errors() -> Iterator[None]:
    try:
        yield
    except NativeError as error:
        raise _map_selection_error(error) from error


def _selection(
    model: str, messages: Messages | None, inputs: str | list[JsonValue] | None,
    request: _Request, *, specific: bool | None,
) -> str:
    payload: dict[str, JsonValue | _Request] = {
        "disable_token_counter": betterlite.disable_token_counter,
        "model": model, "input": inputs, "specific_deployment": specific, "request_kwargs": request,
    }
    if messages is not None:
        payload["messages"] = messages_value(list(messages))
    return to_json(payload).decode()


class RouterCatalog:
    _native_router: NativeRouter

    @cached_property
    def _catalog(self) -> NativeRouterCatalog:
        with native_errors():
            initial = _Attributes.model_validate(self, from_attributes=True)
            data = initial.model_dump_json(exclude_unset=True)
            return NativeRouterCatalog(self._native_router, data)

    @contextmanager
    def _change(self) -> Iterator[NativeRouterCatalog]:
        with native_errors():
            catalog = self._catalog
            try:
                yield catalog
            finally:
                rows, names, state = _CATALOG.validate_json(catalog.attributes())
                self.model_list, self.model_names = rows, names
                self.num_retries, self.retry_after = state.num_retries, state.retry_after
                self.timeout, self.cooldown_time = state.timeout, state.cooldown_time
                if state.max_retries is not None:
                    self.max_retries = state.max_retries
                self.allowed_fails = state.allowed_fails
                self.model_group_alias = state.model_group_alias
                self.model_group_retry_policy = state.model_group_retry_policy
                self.routing_strategy_args = state.routing_strategy_args
                self.enable_tag_filtering = state.enable_tag_filtering
                self.enable_weighted_failover = state.enable_weighted_failover
                self.tag_routing_prefix = state.tag_routing_prefix
                self.retry_policy = state.retry_policy
                self.routing_strategy = state.routing_strategy
                regular, context = state.fallbacks, state.context_window_fallbacks
                self.fallbacks = [] if regular is None else regular
                self.context_window_fallbacks = [] if context is None else context

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with self._change() as catalog:
            catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with self._change() as catalog:
            answer = catalog.add_deployment(deployment.model_dump_json(exclude_none=True))
            return _DEPLOYMENT.validate_json(answer)

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        with self._change() as catalog:
            answer = catalog.upsert_deployment(deployment.model_dump_json(exclude_none=True))
            return _DEPLOYMENT.validate_json(answer)

    def delete_deployment(self, id: str) -> Deployment | None:  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L10183
        with self._change() as catalog:
            return _DEPLOYMENT.validate_json(catalog.delete_deployment(json.dumps(id)))

    def get_deployment(self, model_id: str) -> Deployment | None:
        with native_errors():
            return _DEPLOYMENT.validate_json(self._catalog.deployment(json.dumps(model_id)))

    def get_model_info(self, id: str) -> dict[str, JsonValue] | None:  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L10802
        with native_errors():
            return _INFO.validate_json(self._catalog.model_info(json.dumps(id)))

    def get_model_group_info(self, model_group: str) -> models.ModelGroupInfo | None:
        with native_errors():
            return _GROUP.validate_json(self._catalog.model_group_info(json.dumps(model_group)))

    def get_model_ids(
        self, model_name: str | None = None,
        exclude_team_models: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L11444
    ) -> list[str]:
        with native_errors():
            ids = self._catalog.model_ids(json.dumps(model_name), json.dumps(exclude_team_models))
            return _NAMES.validate_json(ids)

    def has_model_id(self, candidate_id: str) -> bool:
        with native_errors():
            return _FOUND.validate_json(self._catalog.has_model_id(json.dumps(candidate_id)))

    def get_model_names(self, team_id: str | None = None) -> list[str]:
        with native_errors():
            return _NAMES.validate_json(self._catalog.model_names(json.dumps(team_id)))

    def get_model_list(self, model_name: str | None = None, team_id: str | None = None) -> _Rows:
        with native_errors():
            return _ROWS.validate_json(
                self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            )

    def get_model_access_groups(
        self, model_name: str | None = None, model_access_group: str | None = None,
        team_id: str | None = None,
    ) -> _Access:
        with native_errors():
            answer = self._catalog.model_access_groups(
                json.dumps(model_name), json.dumps(model_access_group), json.dumps(team_id)
            )
            return _ACCESS.validate_json(answer)

    def get_settings(self) -> dict[str, JsonValue | RetryPolicy]:
        with native_errors():
            raw = JSON_OBJECT.validate_json(self._catalog.get_settings())
        answer: dict[str, JsonValue | RetryPolicy] = {**raw}
        if raw["retry_policy"] is not None:
            answer["retry_policy"] = RetryPolicy.model_validate(raw["retry_policy"])
        match raw["routing_strategy_args"]:
            case str() as encoded:
                answer["routing_strategy_args"] = JSON_OBJECT.validate_json(encoded)
            case object():
                pass
        return answer

    def update_settings(self, **kwargs: InitValue | models.RoutingStrategy) -> None:
        pairs: list[tuple[str, InitValue | models.RoutingStrategy]] = list(kwargs.items())
        with self._change() as catalog:
            catalog.update_settings(to_json(pairs).decode())

    def get_available_deployment(
        self, model: str, messages: Messages | None = None,
        input: str | list[JsonValue] | None = None,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L14157
        specific_deployment: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L14158
        request_kwargs: _Request | None = None,
    ) -> CatalogRow:
        if request_kwargs is None:
            request_kwargs = {}
        text = _selection(model, messages, input, request_kwargs, specific=specific_deployment)
        with _selection_errors():
            return _ROW.validate_json(self._catalog.available_deployment(text))

    async def async_get_available_deployment(
        self, model: str, request_kwargs: _Request, messages: Messages | None = None,
        input: str | list[JsonValue] | None = None,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L13287
        specific_deployment: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L13288
    ) -> CatalogRow:
        with _selection_errors():
            result = await self._catalog.aavailable_deployment(
                _selection(model, messages, input, request_kwargs, specific=specific_deployment)
            )
        return _ROW.validate_json(result)

    def set_custom_routing_strategy(
        self, CustomRoutingStrategy: models.CustomRoutingStrategyBase,  # noqa: N803  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L14719
    ) -> None:
        del CustomRoutingStrategy
        raise NotImplementedError(
            "set_custom_routing_strategy is not supported by betterlite: "
            "custom routing strategies written in Python cannot run inside the native router"
        )
