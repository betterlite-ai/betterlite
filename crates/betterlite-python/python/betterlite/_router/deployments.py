import inspect
import json
import re
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from typing import Final, TypeAlias

from pydantic import BaseModel, JsonValue, TypeAdapter
from pydantic_core import to_json

from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._native import NativeRouterCatalog
from betterlite._provider.lookup import inferred_provider
from betterlite._router import settings
from betterlite._router.calls import native_errors
from betterlite.types.router import (
    CatalogRow,
    Deployment,
    PatternIndex,
    RouterModelGroupAliasItem,
    RoutingGroup,
)

_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], dict[str, JsonValue]]
_Aliases: TypeAlias = dict[str, str | RouterModelGroupAliasItem]
_Sources: TypeAlias = dict[str, list[CatalogRow]]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
_GROUPS: Final[TypeAdapter[list[RoutingGroup]]] = TypeAdapter(list[RoutingGroup])
DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)


class AliasSettings(BaseModel):
    model_group_alias: _Aliases | None = None


def _virtual_rows(
    concrete: _Sources, groups: list[RoutingGroup], aliases: _Aliases,
) -> _Sources:
    # Group members only ever name concrete deployments, even when another group has that name.
    virtual = {
        group.group_name: [
            row for member in group.models if member in concrete for row in concrete[member]
        ]
        for group in groups if group.group_name not in concrete and group.group_name not in aliases
    }
    for alias, item in aliases.items():
        match item:
            case str():
                target = item
            case dict():
                target = item["model"]
        if target in concrete:
            virtual[alias] = concrete[target]
        elif target not in aliases and target in virtual:
            virtual[alias] = virtual[target]
    return virtual


def _rank(pattern: str) -> tuple[int, int]:
    # Rank the escaped expression, with registration order breaking ties.
    complexity = sum(character in "*+?\\^$|()" for character in pattern)
    return len(pattern), complexity


def _winning_rows(index: PatternIndex, name: str) -> list[CatalogRow]:
    for pattern, rows in index.patterns.items():
        if re.match(pattern, name):
            return rows
    if index.patterns and (provider := inferred_provider(name)) is not None:
        for pattern, rows in index.patterns.items():
            if re.match(pattern, f"{provider}/{name}"):
                return rows
    return []


def _drop_patterns(index: PatternIndex, key: str) -> None:
    for pattern, entries in tuple(index.patterns.items()):
        kept = [row for row in entries if row["model_info"]["id"] != key]
        if kept:
            index.patterns[pattern] = kept
        else:
            del index.patterns[pattern]


def _restore(rows: _Rows, sources: list[CatalogRow]) -> None:
    for row, source in zip(rows, sources, strict=True):
        info = deepcopy(source["model_info"])
        if "access_groups" not in JSON_OBJECT.validate_python(row["model_info"]):
            info.pop("access_groups", None)
        row["model_info"] = info


class RouterDeployments:
    model_list: list[CatalogRow]
    pattern_router: PatternIndex
    team_pattern_routers: dict[str, PatternIndex]
    _catalog: NativeRouterCatalog
    _publish: Callable[[str], str]
    _snapshot: Callable[[], str]
    _groups: _Rows | None = None

    def _init_rows(self, rows: list[CatalogRow]) -> None:
        self.model_list = rows
        # Native startup consumes the environment restriction once it matches.
        self._retained = any("supported_environments" in row["model_info"] for row in rows)
        self.model_id_to_deployment_index_map = {
            str(row["model_info"]["id"]): index for index, row in enumerate(rows)
        }
        self._groups = None

    def _register_patterns(self, row: CatalogRow) -> None:
        if "*" in row["model_name"]:
            self.pattern_router.add(row["model_name"], row)
        info = row["model_info"]
        match info.get("team_id"), info.get("team_public_model_name"):
            case str() as team, str() as public if "*" in public:
                self.team_pattern_routers.setdefault(team, PatternIndex()).add(public, row)
            case object():
                pass

    def _sort_patterns(self) -> None:
        for index in (self.pattern_router, *self.team_pattern_routers.values()):
            ordered = sorted(index.patterns, key=_rank, reverse=True)
            index.patterns = {key: index.patterns[key] for key in ordered}

    def _edited(self, answer: str, *, deleted: bool = False) -> Deployment | None:
        changed = DEPLOYMENT.validate_json(answer)
        if changed is None:
            return None
        key = str(changed.model_info.id)
        rows, self.model_names, _ = _CATALOG.validate_json(self._catalog.attributes())
        ids = self.model_id_to_deployment_index_map
        removed = ids.pop(key, None)
        retained = self.model_list.copy()
        if removed is not None:
            previous = retained.pop(removed)
            for other, position in ids.items():
                if position > removed:
                    ids[other] = position - 1
            for index in (self.pattern_router, *self.team_pattern_routers.values()):
                _drop_patterns(index, key)
            if deleted:
                changed = Deployment.model_validate(previous)
        if not deleted:
            ids[key] = len(retained)
            retained.append(rows[-1])
            self._register_patterns(rows[-1])
            self._sort_patterns()
        self.model_list = retained
        self._groups = None
        return changed

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with native_errors():
            self._catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))
            rows, self.model_names, _ = _CATALOG.validate_json(self._catalog.attributes())
            self._init_rows(rows)
            self.pattern_router, self.team_pattern_routers = PatternIndex(), {}
            for row in rows:
                self._register_patterns(row)
            self._sort_patterns()
        self.get_model_list()

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with native_errors():
            payload = deployment.model_dump_json(exclude_none=True)
            return self._edited(self._catalog.add_deployment(payload))

    def _indexed_deployment(self, model_id: str) -> Deployment | None:
        with native_errors():
            current = DEPLOYMENT.validate_json(self._catalog.deployment(json.dumps(model_id)))
        position = self.model_id_to_deployment_index_map.get(model_id)
        if current is None or position is None:
            return current
        return Deployment.model_validate(deepcopy(self.model_list[position]))

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        key = deployment.model_info.id
        previous = self._indexed_deployment(key) if key is not None else None
        if (
            previous is not None
            and previous.model_name == deployment.model_name
            and previous.litellm_params == deployment.litellm_params
            and previous.model_info == deployment.model_info
        ):
            return None
        payload = deployment.model_dump_json(exclude_none=True)
        with native_errors():
            changed = self._edited(self._catalog.upsert_deployment(payload))
            if changed is None and previous is not None:
                # Removing only the consumed restriction still moves the deployment to the end.
                self._catalog.delete_deployment(json.dumps(key))
                return self._edited(self._catalog.add_deployment(payload))
            return changed

    def _sync_aliases(self) -> _Aliases:
        aliases = AliasSettings.model_validate(self, from_attributes=True).model_group_alias
        if JSON_OBJECT.validate_json(self._snapshot())["model_group_alias"] != aliases:
            self._publish(to_json((("model_group_alias", aliases),)).decode())
        return _Aliases() if aliases is None else aliases

    def _named_sources(
        self, name: str, team: str | None, concrete: _Sources, virtual: _Sources,
    ) -> list[CatalogRow]:
        public = [
            row for row in self.model_list
            if team is not None and row["model_info"].get("team_id") == team
            and row["model_info"].get("team_public_model_name") == name
        ]
        if not public and name in concrete:
            public = [
                row for row in concrete[name]
                if team is None or row["model_info"].get("team_id") in (None, team)
            ]
        if name in virtual:
            public.extend(virtual[name])
        if public:
            return public
        matched = _winning_rows(self.pattern_router, name)
        if team is not None and team in self.team_pattern_routers:
            return matched + _winning_rows(self.team_pattern_routers[team], name)
        return matched

    def _restore_metadata(
        self, rows: _Rows, aliases: _Aliases, name: str | None, team: str | None,
    ) -> None:
        concrete: _Sources = {}
        for row in self.model_list:
            if row["model_name"]:
                concrete.setdefault(row["model_name"], []).append(row)
        settings_view = JSON_OBJECT.validate_json(self._snapshot())
        groups = _GROUPS.validate_python(settings_view["routing_groups"])
        virtual = _virtual_rows(concrete, groups, aliases)
        if name is not None:
            _restore(rows, self._named_sources(name, team, concrete, virtual))
            return
        end = len(rows) - len(self.model_list)
        _restore(rows[end:], self.model_list)
        # Native listing already filters hidden aliases and orders the group rows.
        displayed: dict[str, _Rows] = {}
        for item in rows[:end]:
            displayed.setdefault(str(item["model_name"]), []).append(item)
        for key, items in displayed.items():
            _restore(items, virtual[key])

    def get_model_list(
        self, model_name: str | None = None, team_id: str | None = None,
    ) -> _Rows:
        with native_errors():
            aliases = self._sync_aliases()
            data = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            rows = _ROWS.validate_json(data)
            if rows and self._retained:
                self._restore_metadata(rows, aliases, model_name, team_id)
        if model_name is not None:
            return rows
        end = len(rows) - len(self.model_list)
        order = {name: _Rows() for name in aliases}
        groups: _Rows = []
        for row in rows[:end]:
            (order[key] if (key := str(row["model_name"])) in order else groups).append(row)
        if self._groups is None:
            self._groups = groups
        return [row for group in order.values() for row in group] + self._groups + rows[end:]

    def get_model_names(self, team_id: str | None = None) -> list[str]:
        names: list[str] = []
        for row in self.get_model_list():
            if not (info := JSON_OBJECT.validate_python(row["model_info"])).get("team_id"):
                names.append(str(row["model_name"]))
            elif info["team_id"] == team_id and (public := info.get("team_public_model_name")):
                names.append(str(public))
        return names
