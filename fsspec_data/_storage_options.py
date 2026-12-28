"""Strict dataclasses for connection options, with optional Pydantic v2 diagnostics."""

from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Annotated, TypeVar, dataclass_transform

try:
    import pydantic
except ModuleNotFoundError as exc:
    if exc.name != "pydantic":
        raise
    pydantic = None

_PYDANTIC_V2 = pydantic is not None and pydantic.VERSION.startswith("2.")
_T = TypeVar("_T")

if _PYDANTIC_V2:
    from pydantic import WithJsonSchema

    # A live handle is valid in Python but has no JSON representation.
    Live = Annotated[_T, WithJsonSchema({"not": {}, "description": "Supply a live Python object."})]
else:
    Live = Annotated[_T, "Supply a live Python object."]


@dataclass_transform(frozen_default=True, kw_only_default=True, field_specifiers=(field,))
def options_model(cls):
    if _PYDANTIC_V2:
        from pydantic import ConfigDict
        from pydantic.dataclasses import dataclass as validated

        config = ConfigDict(strict=True, extra="forbid", hide_input_in_errors=True, arbitrary_types_allowed=True)
        return validated(cls, config=config, frozen=True, kw_only=True)
    return dataclass(cls, frozen=True, kw_only=True)


class Options:
    if _PYDANTIC_V2:

        @pydantic.model_validator(mode="wrap")
        @classmethod
        def _redact_errors(cls, data, handler):
            try:
                return handler(data)
            except pydantic.ValidationError as exc:
                from pydantic_core import PydanticCustomError

                # Some error codes (e.g. sequence_str) cannot be reconstructed
                # by name. Keep the message and location without the input or context.
                errors = [
                    {"type": PydanticCustomError(error["type"], error["msg"]), "loc": error["loc"], "input": "<redacted>"}
                    for error in exc.errors(include_input=False, include_context=False)
                ]
                raise pydantic.ValidationError.from_exception_data(exc.title, errors, hide_input=True) from None


def require_type(name, value, expected):
    if not isinstance(value, expected) or (isinstance(value, bool) and expected is int):
        raise TypeError(f"invalid type for {name}")


def optional_type(name, value, expected):
    if value is not None:
        require_type(name, value, expected)


def validate_native_options(options):
    if options is not None:
        require_type("storage_options", options, Mapping)
        if any(not isinstance(key, str) or not isinstance(value, (str, bool, int, float)) for key, value in options.items()):
            raise TypeError("storage_options require string keys and scalar values")
