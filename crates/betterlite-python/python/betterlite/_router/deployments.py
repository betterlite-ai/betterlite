import inspect
import json
from collections import defaultdict, deque
from collections.abc import Callable, Generator, Mapping, Sequence
from contextlib import contextmanager
from itertools import chain
from typing import Final, TypeAlias

from pydantic import BaseModel, JsonValue, TypeAdapter
from pydantic_core import to_json

from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._native import NativeRouterCatalog
from betterlite._router import settings
from betterlite._router.calls import native_errors
from betterlite.types.router import CatalogRow, Deployment, RouterModelGroupAliasItem, RoutingGroup

_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], dict[str, JsonValue]]
_Aliases: TypeAlias = dict[str, str | RouterModelGroupAliasItem]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)
_GROUPS: Final[TypeAdapter[list[RoutingGroup]]] = TypeAdapter(list[RoutingGroup])
_ENV: Final = "supported_environments"


class AliasSettings(BaseModel):
    model_group_alias: _Aliases | None = None


class _Source(BaseModel, frozen=True):
    id: str
    team_id: str | None = None
    team_public_model_name: str | None = None


def _restore(
    rows: Sequence[CatalogRow | dict[str, JsonValue]], sources: Sequence[CatalogRow],
    projected: Sequence[tuple[str, CatalogRow]] = (),
) -> None:
    # IDs repeat across names and teams, and identical deployments share a generated ID.
    retained: defaultdict[tuple[str, _Source], deque[JsonValue]] = defaultdict(deque[JsonValue])
    direct = ((row["model_name"], row) for row in sources)
    for name, source in chain(direct, projected):
        info = source["model_info"]
        retained[name, _Source.model_validate(info)].append(info.get(_ENV))
    for row in rows:
        info = JSON_OBJECT.validate_python(row["model_info"])
        values = retained.get((str(row["model_name"]), _Source.model_validate(info)))
        if values and (env := values.popleft()) is not None:
            row["model_info"] = {**info, _ENV: env}


class RouterDeployments:
    model_list: list[CatalogRow]
    _catalog: NativeRouterCatalog
    _publish: Callable[[str], str]
    _snapshot: Callable[[], str]
    _groups: _Rows | None = None

    @contextmanager
    def _change(self, *, replace: bool = False) -> Generator[NativeRouterCatalog, None, None]:
        with native_errors():
            before = self._catalog.attributes()
            yield self._catalog
            if (after := self._catalog.attributes()) != before or replace:
                rows, self.model_names, _ = _CATALOG.validate_json(after)
                if not replace:
                    # An add or upsert puts the incoming deployment last, with its own metadata.
                    survivors = rows if len(rows) < len(self.model_list) else rows[:-1]
                    _restore(survivors, self.model_list)
                self.model_list, self._groups = rows, None

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with self._change(replace=True) as catalog:
            catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))
        self.get_model_list()

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with self._change() as catalog:
            answer = catalog.add_deployment(deployment.model_dump_json(exclude_none=True))
            return DEPLOYMENT.validate_json(answer)

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        key = deployment.model_info.id
        matching = (row for row in reversed(self.model_list) if row["model_info"]["id"] == key)
        old = next(matching, None)
        if old is not None:
            saved = Deployment.model_validate(old)
            if (saved.model_name == deployment.model_name
                    and saved.litellm_params == deployment.litellm_params
                    and saved.model_info == deployment.model_info):
                return None
        with self._change() as catalog:
            answer = catalog.upsert_deployment(deployment.model_dump_json(exclude_none=True))
            changed = DEPLOYMENT.validate_json(answer)
        # Native startup consumed matching environments, so removing just that field is invisible.
        if changed is None and old is not None and _ENV in old["model_info"]:
            with self._change() as catalog:
                catalog.delete_deployment(json.dumps(key))
            return self.add_deployment(deployment)
        return changed

    def _sync_aliases(self) -> _Aliases:
        aliases = AliasSettings.model_validate(self, from_attributes=True).model_group_alias
        if JSON_OBJECT.validate_json(self._snapshot())["model_group_alias"] != aliases:
            self._publish(to_json((("model_group_alias", aliases),)).decode())
        return _Aliases() if aliases is None else aliases

    def _projections(self, aliases: _Aliases, lookup: str | None) -> list[tuple[str, CatalogRow]]:
        members: defaultdict[str, list[CatalogRow]] = defaultdict(list[CatalogRow])
        for row in self.model_list:
            members[row["model_name"]].append(row)
        snapshot = JSON_OBJECT.validate_json(self._snapshot())
        projected: list[tuple[str, CatalogRow]] = []
        for group in _GROUPS.validate_python(snapshot["routing_groups"]):
            name = group.group_name
            if name not in members and name not in aliases:
                members[name] = [row for model in group.models for row in members[model]]
                projected.extend((name, row) for row in members[name])
        for name, target in _alias_targets(aliases):
            projected.extend((name, row) for row in members[target])
        if lookup is not None:
            projected.extend(
                (lookup, row) for row in self.model_list if "*" in row["model_name"]
                or "*" in str(row["model_info"].get("team_public_model_name"))
            )
        return projected

    def _restore_listing(self, rows: _Rows, aliases: _Aliases, requested: str | None) -> None:
        if not any(_ENV in row["model_info"] for row in self.model_list):
            return
        projected = self._projections(aliases, requested)
        if requested is not None:
            _restore(rows, self.model_list, projected)
            return

        # An alias can share both the name and ID of an ordinary deployment.
        end = len(rows) - len(self.model_list)
        _restore(rows[:end], (), projected)
        _restore(rows[end:], self.model_list)

    def get_model_list(
        self, model_name: str | None = None, team_id: str | None = None,
    ) -> _Rows:
        with native_errors():
            aliases = self._sync_aliases()
            data = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            rows = _ROWS.validate_json(data)
            self._restore_listing(rows, aliases, model_name)
        if model_name is not None:
            return rows
        order = {name: _Rows() for name in aliases}
        groups: _Rows = []
        end = len(rows) - len(self.model_list)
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


def _alias_targets(aliases: _Aliases) -> Generator[tuple[str, str], None, None]:
    for name, value in aliases.items():
        match value:
            case str():
                yield name, value
            case Mapping():
                yield name, value["model"]
