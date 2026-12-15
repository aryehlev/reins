"""Dataclass records that read and write the protocol's JSON objects.

A record is a dataclass whose fields are named after the JSON members. ``from_json`` decodes nested records,
lists of records and errors from the field annotations and keeps every member it does not know in ``extra``
(when the record has that field), so nothing the runtime sends is lost. ``to_json`` omits fields that are
``None`` (or :data:`MISSING`, for a field where ``None`` is an explicit ``null``) and writes ``extra`` back.
"""

from __future__ import annotations

import dataclasses
import types
import typing
from typing import Any, ClassVar, TypeVar, Union

from .errors import Error

T = TypeVar("T", bound="Record")

_NoneType = type(None)


class _Missing:
    def __repr__(self) -> str:
        return "MISSING"

    def __bool__(self) -> bool:
        return False


#: The value of a member that is absent (as opposed to ``null``).
MISSING: Any = _Missing()


class Record:
    """Mixin of the protocol's dataclasses."""

    __decoders__: ClassVar[dict[str, Any] | None] = None

    def to_json(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        for field in dataclasses.fields(self):  # type: ignore[arg-type]
            if field.name == "extra" or field.metadata.get("skip"):
                continue
            value = getattr(self, field.name)
            if value is MISSING or (value is None and not field.metadata.get("null") and field.default is not MISSING):
                continue
            out[field.metadata.get("json", field.name)] = encode(value)
        extra = getattr(self, "extra", None)
        if extra:
            for key, value in extra.items():
                out.setdefault(key, value)
        return out

    @classmethod
    def from_json(cls: type[T], value: Any) -> T:
        if isinstance(value, cls):
            return value
        if not isinstance(value, dict):
            raise TypeError(f"{cls.__name__} expects a JSON object, not {type(value).__name__}")
        decoders = cls._decoders()
        names = {
            field.metadata.get("json", field.name): field
            for field in dataclasses.fields(cls)  # type: ignore[arg-type]
            if not field.metadata.get("skip")
        }
        kwargs: dict[str, Any] = {}
        extra: dict[str, Any] = {}
        for key, member in value.items():
            field = names.get(key)
            if field is None or field.name == "extra":
                extra[key] = member
                continue
            decoder = decoders.get(field.name)
            kwargs[field.name] = decoder(member) if decoder is not None and member is not None else member
        if "extra" in {field.name for field in dataclasses.fields(cls)}:  # type: ignore[arg-type]
            kwargs["extra"] = extra
        return cls(**kwargs)

    @classmethod
    def _decoders(cls) -> dict[str, Any]:
        cached = cls.__dict__.get("__decoders__")
        if cached is not None:
            return cached
        hints = typing.get_type_hints(cls)
        decoders: dict[str, Any] = {}
        for field in dataclasses.fields(cls):  # type: ignore[arg-type]
            decoder = _decoder_for(hints.get(field.name))
            if decoder is not None:
                decoders[field.name] = decoder
        cls.__decoders__ = decoders
        return decoders


def _decoder_for(hint: Any) -> Any:
    if hint is None:
        return None
    origin = typing.get_origin(hint)
    if origin in (Union, types.UnionType):
        options = [option for option in typing.get_args(hint) if option is not _NoneType]
        if len(options) == 1:
            return _decoder_for(options[0])
        return None
    if origin in (list, typing.List):
        (item,) = typing.get_args(hint) or (Any,)
        inner = _decoder_for(item)
        if inner is None:
            return None
        return lambda value: [inner(element) for element in value] if isinstance(value, list) else value
    if origin in (dict, typing.Dict):
        args = typing.get_args(hint)
        inner = _decoder_for(args[1]) if len(args) == 2 else None
        if inner is None:
            return None
        return lambda value: {key: inner(element) for key, element in value.items()} if isinstance(value, dict) else value
    if hint is Error:
        return Error.from_json
    if isinstance(hint, type) and callable(getattr(hint, "from_json", None)):
        return lambda value: hint.from_json(value) if isinstance(value, dict) else value
    return None


def encode(value: Any) -> Any:
    """The JSON tree of a value that may hold records, errors and other objects with ``to_json``."""
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    to_json = getattr(value, "to_json", None)
    if callable(to_json):
        return encode(to_json())
    if isinstance(value, dict):
        return {key: encode(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [encode(item) for item in value]
    return value
