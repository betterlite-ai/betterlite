import hashlib
import json
import os
import re
from collections.abc import Iterator
from copy import deepcopy
from typing import Final

from pydantic import ConfigDict, JsonValue, TypeAdapter, with_config
from typing_extensions import NotRequired, TypedDict

from betterlite import _router_types
from betterlite._custom_routing import CustomRoutingStrategyBase
from betterlite._router_types import *  # noqa: F403  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/router.py#L890

__all__ = ["CustomRoutingStrategyBase"]
__all__ += _router_types.__all__


@with_config(ConfigDict(extra="allow"))
class CatalogRow(TypedDict):
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: dict[str, JsonValue]


class _CatalogInput(TypedDict):
    model_list: NotRequired[list[dict[str, JsonValue]]]
    default_litellm_params: NotRequired[dict[str, JsonValue]]


_INPUT: Final[TypeAdapter[_CatalogInput]] = TypeAdapter(_CatalogInput)
_ROW: Final[TypeAdapter[CatalogRow]] = TypeAdapter(CatalogRow)
_TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
_FIELDS: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
_ENVIRONMENTS: Final[TypeAdapter[list[str]]] = TypeAdapter(list[str])


def _deployment_id(group: str, params: dict[str, JsonValue]) -> str:
    digest = hashlib.sha256(group.encode())
    # LiteLLM hashes parameters in insertion order and uses JSON only for nested dictionaries.
    for key, value in params.items():
        digest.update(key.encode())
        match value:
            case dict():
                digest.update(json.dumps(value).encode())
            case str() | int() | float() | list() | None:
                digest.update(str(value).encode())
    return digest.hexdigest()


def _organizations(params: dict[str, JsonValue]) -> Iterator[dict[str, JsonValue]]:
    match params.get("organization"):
        case list() as organizations:
            for name in organizations:
                yield {**params, "organization": name}
        case str() | int() | float() | dict() | None:
            yield params


def _resolve_source(source: JsonValue) -> None:
    match source:
        case {"parameters": dict() as fields}:
            for key in ("endpoint", "key"):
                value: JsonValue = fields.get(key)
                match value:
                    case str() if value.startswith("os.environ/"):
                        raw = os.environ.get(value.removeprefix("os.environ/"))
                        fields[key] = "" if raw is None else raw
                    case str() | int() | float() | list() | dict() | None:
                        pass
        case str() | int() | float() | list() | dict() | None:
            pass


def _active(info: dict[str, JsonValue]) -> bool:
    if (supported := info.get("supported_environments")) is None:
        return True
    environments = _ENVIRONMENTS.validate_python(supported)
    environment = os.environ.get("LITELLM_ENVIRONMENT")
    if environment is None or environment not in _router_types.VALID_LITELLM_ENVIRONMENTS:
        raise ValueError("A valid LITELLM_ENVIRONMENT is required for supported_environments")
    if not set(environments).issubset(_router_types.VALID_LITELLM_ENVIRONMENTS):
        raise ValueError("Invalid supported_environments entry")
    return environment in environments


def _specificity(pattern: str) -> tuple[int, int]:
    complexity = sum(pattern.count(char) for char in "*+?\\^$|()")
    return len(pattern), complexity


class PatternIndex:
    def __init__(self) -> None:
        self.patterns: dict[str, list[CatalogRow]] = {}

    def add(self, name: str, row: CatalogRow) -> None:
        pattern = re.escape(name).replace(r"\*", "(.*)")
        self.patterns.setdefault(pattern, []).append(deepcopy(row))


class DeploymentCatalog:
    def __init__(self, settings: str) -> None:
        self.rows: list[CatalogRow] = []
        self.names: set[str] = set()
        self.models: list[str] = []
        self.by_id: dict[str, int] = {}
        self.by_name: dict[str, list[int]] = {}
        self.by_team: dict[tuple[str, str], list[int]] = {}
        self.pattern_ids: list[str] = []
        self.patterns = PatternIndex()
        self.team_patterns: dict[str, PatternIndex] = {}
        loaded = _INPUT.validate_json(settings)
        defaults = loaded.get("default_litellm_params")
        self.defaults: dict[str, JsonValue] = {} if defaults is None else defaults

        entries = loaded.get("model_list")
        if entries is not None:
            for entry in entries:
                self._expand(entry)
        for index in (self.patterns, *self.team_patterns.values()):
            ordered = sorted(index.patterns, key=_specificity, reverse=True)
            index.patterns = {key: index.patterns[key] for key in ordered}

    def _expand(self, entry: dict[str, JsonValue]) -> None:
        group = _TEXT.validate_python(entry.pop("model_name"))
        self.names.add(group)
        params = _FIELDS.validate_python(entry.pop("litellm_params"))
        raw_info = entry.pop("model_info", None)
        info: dict[str, JsonValue] = {} if raw_info is None else _FIELDS.validate_python(raw_info)
        if "id" not in info:
            info["id"] = _deployment_id(group, params)
        if not _active(info):
            return
        for expanded in _organizations(params):
            for key in ("rpm", "tpm"):
                if key in entry and expanded.get(key) is None:
                    expanded[key] = entry[key]
            self._append(_router_types.Deployment(
                model_name=group, model_info=info,
                litellm_params=_router_types.LiteLLM_Params.model_validate(expanded),
                **entry,
            ))

    def _append(self, deployment: _router_types.Deployment) -> None:
        index = len(self.rows)
        row = _ROW.validate_python(deployment.to_json(exclude_none=True, mode="json"))
        self.rows.append(row)
        self.models.append(deployment.litellm_params.model)
        group = deployment.model_name
        self.by_name.setdefault(group, []).append(index)
        info = deployment.model_info
        if info.id is not None:
            self.by_id[info.id] = index
            if "*" in group:
                self.pattern_ids.append(info.id)
                self.patterns.add(group, row)
        if info.team_id is not None and info.team_public_model_name is not None:
            key = info.team_id, info.team_public_model_name
            self.by_team.setdefault(key, []).append(index)
            if "*" in info.team_public_model_name:
                patterns = self.team_patterns.setdefault(info.team_id, PatternIndex())
                patterns.add(info.team_public_model_name, row)
        match row["litellm_params"].get("dataSources"):
            case list() as sources:
                for source in sources:
                    _resolve_source(source)
            case str() | int() | float() | dict() | None:
                pass
