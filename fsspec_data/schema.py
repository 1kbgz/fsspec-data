from __future__ import annotations

import importlib.metadata
import re
import threading
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from enum import Enum
from importlib import import_module
from typing import Any, TypeAlias, cast
from urllib.parse import urlsplit

import fsspec
import pyarrow as pa

from .confluent import fetch_confluent_schema

SCHEMA_FORMAT_ENTRY_POINT_GROUP = "fsspec_data.schema_formats"
SCHEMA_PROVIDER_ENTRY_POINT_GROUP = "fsspec_data.schema_providers"
_rust = import_module(".fsspec_data", __package__)


class SchemaFormat(str, Enum):
    ARROW_IPC = "arrow-ipc-schema"
    ARROW_JSON = "arrow-json"
    JSON_SCHEMA = "json-schema"
    AVRO = "avro-schema"

    @classmethod
    def _missing_(cls, value):
        value = _normalize_name(value)
        if value in cls._value2member_map_:
            return cls._value2member_map_[value]
        member = str.__new__(cls, value)
        member._name_ = value
        member._value_ = value
        return member


@dataclass(frozen=True)
class SchemaRef:
    url: str
    format: SchemaFormat | str | None = None
    storage_options: Mapping[str, Any] = field(default_factory=dict, repr=False)

    def __post_init__(self) -> None:
        if not isinstance(self.url, str) or not self.url:
            raise ValueError("schema reference URL must be a non-empty string")
        if self.format is not None:
            object.__setattr__(self, "format", SchemaFormat(self.format))
        if not isinstance(self.storage_options, Mapping):
            raise TypeError("schema reference storage_options must be a mapping")
        object.__setattr__(self, "storage_options", dict(self.storage_options))


@dataclass(frozen=True)
class SchemaProvenance:
    source: str
    format: str
    provider: str
    identifier: str | None = None
    version: str | None = None


@dataclass(frozen=True)
class ResolvedSchema:
    schema: pa.Schema
    provenance: SchemaProvenance


@dataclass(frozen=True)
class SchemaDocument:
    data: bytes
    format: SchemaFormat | str
    provenance: SchemaProvenance

    def __post_init__(self) -> None:
        object.__setattr__(self, "format", SchemaFormat(self.format))


SchemaInput: TypeAlias = pa.Schema | SchemaRef | str | Mapping[str, Any] | Sequence[Mapping[str, Any]] | None
SchemaDecoder: TypeAlias = Callable[[bytes], pa.Schema]
SchemaProvider: TypeAlias = Callable[[SchemaRef], SchemaDocument]


def _normalize_name(value: str) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[a-z][a-z0-9+.-]*", value.strip().lower()):
        raise ValueError("invalid schema registration name")
    return value.strip().lower()


class SchemaResolverRegistry:
    def __init__(self, *, discover_entry_points: bool = True, _shared: bool = False) -> None:
        self._native = _rust.NativeSchemaRegistry(_shared)
        self._discover_entry_points = discover_entry_points
        self._entries = {}
        self._lock = threading.RLock()
        self._loading = threading.local()

    def register(self, format: SchemaFormat | str, decoder: SchemaDecoder, *, replace: bool = False) -> None:
        if not callable(decoder):
            raise TypeError("schema decoder must be callable")
        self._native.register_format(SchemaFormat(format).value, decoder, replace)

    def register_provider(self, protocol: str, provider: SchemaProvider, *, replace: bool = False) -> None:
        if not callable(provider):
            raise TypeError("schema provider must be callable")
        self._native.register_provider(_normalize_name(protocol), provider, replace, False)

    def _discover(self, kind: str, name: str) -> None:
        if not self._discover_entry_points or self._native.registered(kind, name):
            return
        group = SCHEMA_FORMAT_ENTRY_POINT_GROUP if kind == "format" else SCHEMA_PROVIDER_ENTRY_POINT_GROUP
        with self._lock:
            if group not in self._entries:
                entries = {}
                for entry in importlib.metadata.entry_points(group=group):
                    entries.setdefault(_normalize_name(entry.name), []).append(entry)
                self._entries[group] = entries
            entries = self._entries[group].get(name, [])
            if len(entries) > 1:
                raise ValueError(f"duplicate {group} entry points for {name!r}")
            if not entries:
                return
        key = (kind, name)
        loading = getattr(self._loading, "names", set())
        if key in loading:
            raise RuntimeError(f"recursive schema entry point lookup for {name!r}")
        self._loading.names = loading | {key}
        try:
            implementation = entries[0].load()
        finally:
            self._loading.names = loading
        with self._lock:
            if not self._native.registered(kind, name):
                register = self.register if kind == "format" else self.register_provider
                try:
                    register(name, implementation)
                except ValueError:
                    if not self._native.registered(kind, name):
                        raise

    def decoder(self, format: SchemaFormat | str) -> SchemaDecoder:
        name = SchemaFormat(format).value
        self._discover("format", name)
        return self._native.decoder(name)

    def provider(self, protocol: str) -> SchemaProvider | None:
        if not protocol:
            return None
        protocol = _normalize_name(protocol)
        self._discover("provider", protocol)
        return self._native.provider(protocol)

    def formats(self) -> tuple[str, ...]:
        """Installed formats, without importing entry points."""
        return tuple(self._native.names(False))

    def providers(self) -> tuple[str, ...]:
        """Installed provider protocols, without importing entry points."""
        return tuple(self._native.names(True))

    def resolve(self, reference: SchemaRef) -> ResolvedSchema:
        provider = self.provider(urlsplit(reference.url).scheme.lower()) or _resolve_fsspec_document
        document = provider(reference)
        if not isinstance(document, SchemaDocument):
            raise TypeError("schema providers must return a SchemaDocument")
        format = SchemaFormat(document.format)
        if reference.format is not None and SchemaFormat(reference.format) != format:
            raise ValueError(f"schema reference requested {SchemaFormat(reference.format).value!r} but provider returned {format.value!r}")
        return ResolvedSchema(self.decoder(format)(document.data), replace(document.provenance, format=format.value))


def normalize_schema(value: SchemaInput) -> pa.Schema | SchemaRef | None:
    if value is None or isinstance(value, (pa.Schema, SchemaRef)):
        return value
    if isinstance(value, str):
        return SchemaRef(value)
    if isinstance(value, Mapping) and "url" in value:
        unknown = set(value) - {"url", "format", "storage_options"}
        if unknown:
            raise ValueError(f"unknown schema reference options: {', '.join(sorted(unknown))}")
        return SchemaRef(
            url=value["url"],
            format=value.get("format"),
            storage_options=value.get("storage_options", {}),
        )
    return schema_from_options(value)


def resolve_schema(
    value: pa.Schema | SchemaRef | None,
    registry: SchemaResolverRegistry | None = None,
) -> ResolvedSchema | None:
    if value is None:
        return None
    if isinstance(value, pa.Schema):
        return ResolvedSchema(value, SchemaProvenance(source="inline", format="arrow", provider="inline"))
    return (registry or DEFAULT_SCHEMA_RESOLVERS).resolve(value)


def schema_from_options(value: Mapping[str, Any] | Sequence[Mapping[str, Any]]) -> pa.Schema:
    fields = value.get("fields") if isinstance(value, Mapping) else value
    if not isinstance(fields, Sequence) or isinstance(fields, (str, bytes)):
        raise TypeError("schema options must contain a sequence of fields")
    parsed_fields = []
    for schema_field in fields:
        if not isinstance(schema_field, Mapping):
            raise TypeError("schema fields must be mappings")
        parsed_fields.append(_field_from_options(cast(Mapping[str, Any], schema_field)))
    return pa.schema(parsed_fields)


def _field_from_options(value: Mapping[str, Any]) -> pa.Field:
    if not isinstance(value, Mapping):
        raise TypeError("schema fields must be mappings")
    try:
        name = value["name"]
        data_type = value["type"]
    except KeyError as error:
        raise ValueError(f"schema field is missing {error.args[0]!r}") from error
    if not isinstance(name, str) or not isinstance(data_type, (str, pa.DataType)):
        raise TypeError("schema field name and type must be strings or PyArrow data types")
    if isinstance(data_type, str):
        data_type = pa.type_for_alias(data_type)
    nullable = value.get("nullable", True)
    if not isinstance(nullable, bool):
        raise TypeError("schema field nullable must be a boolean")
    return pa.field(name, data_type, nullable=nullable)


def _format_from_url(url: str) -> SchemaFormat:
    path = url.split("?", 1)[0].lower()
    if path.endswith((".arrow", ".ipc", ".arrowschema")):
        return SchemaFormat.ARROW_IPC
    if path.endswith(".avsc"):
        return SchemaFormat.AVRO
    raise ValueError(f"schema format cannot be inferred from {url!r}; provide format explicitly")


def _resolve_fsspec_document(reference: SchemaRef) -> SchemaDocument:
    format = SchemaFormat(reference.format) if reference.format is not None else _format_from_url(reference.url)
    with fsspec.open(reference.url, "rb", **reference.storage_options) as file:
        data = file.read()
    return SchemaDocument(
        data=data,
        format=format,
        provenance=SchemaProvenance(source=reference.url, format=format.value, provider="fsspec"),
    )


_CONFLUENT_FORMATS = {"JSON": SchemaFormat.JSON_SCHEMA, "AVRO": SchemaFormat.AVRO}


def _resolve_confluent_document(reference: SchemaRef) -> SchemaDocument:
    document = fetch_confluent_schema(reference.url, reference.storage_options)
    if document.references:
        raise ValueError("Confluent schema references are not supported yet")
    format = _CONFLUENT_FORMATS.get(document.schema_type)
    if format is None:
        raise ValueError(f"Confluent schema type {document.schema_type!r} is not supported")
    return SchemaDocument(
        data=document.schema.encode(),
        format=format,
        provenance=SchemaProvenance(
            source=reference.url,
            format=format.value,
            provider="confluent",
            identifier=document.schema_id,
            version=document.version,
        ),
    )


DEFAULT_SCHEMA_RESOLVERS = SchemaResolverRegistry(_shared=True)
DEFAULT_SCHEMA_RESOLVERS._native.register_provider("confluent", _resolve_confluent_document, False, True)

register_schema_format = DEFAULT_SCHEMA_RESOLVERS.register
register_schema_provider = DEFAULT_SCHEMA_RESOLVERS.register_provider
