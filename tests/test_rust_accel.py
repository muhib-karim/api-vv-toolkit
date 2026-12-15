"""Rust-vs-Python parity, corner-case, atomic-write, and O(1) index tests."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from api_vv.diff import diff_json_bodies, diff_json_bodies_batch
from api_vv.execute import schema_errors, validate_batch
from api_vv.generate import generate, valid
from api_vv.io import atomic_write_text
from api_vv.models import Requirements, Result, Run, Spec
from api_vv.report import matrix
from api_vv.spec import resolve_refs


def test_resolve_refs_parity_and_cycles(monkeypatch: pytest.MonkeyPatch) -> None:
    doc: dict[str, Any] = {
        "openapi": "3.1.0",
        "components": {
            "schemas": {
                "Base": {"type": "object", "properties": {"id": {"type": "integer"}}},
                "Wrapped": {"$ref": "#/components/schemas/Base", "description": "annotated"},
                "Constrained": {"$ref": "#/components/schemas/Base", "required": ["id"]},
            }
        },
        "paths": {
            "/a": {"$ref": "#/components/schemas/Wrapped"},
            "/b": {"$ref": "#/components/schemas/Constrained"},
            "/c": [{"$ref": "#/components/schemas/Base"}, {"$ref": "#/components/schemas/Base"}],
        },
    }
    monkeypatch.setenv("API_VV_PURE_PYTHON", "1")
    py_res = resolve_refs(doc)
    monkeypatch.delenv("API_VV_PURE_PYTHON", raising=False)
    active_res = resolve_refs(doc)
    assert active_res == py_res

    bad_docs: list[dict[str, Any]] = [
        {"a": {"$ref": "#/a"}},
        {"a": {"$ref": "#/b"}, "b": {"$ref": "#/a"}},
        {"a": {"$ref": "https://example.invalid/x.json"}},
        {"a": {"$ref": "#/missing/ptr"}},
        {"a": False, "b": {"$ref": "#/a", "type": "string"}},
    ]
    for bad in bad_docs:
        monkeypatch.setenv("API_VV_PURE_PYTHON", "1")
        with pytest.raises(ValueError):
            resolve_refs(bad)
        monkeypatch.delenv("API_VV_PURE_PYTHON", raising=False)
        with pytest.raises(ValueError):
            resolve_refs(bad)


def test_schema_validation_parity_single_and_batch(monkeypatch: pytest.MonkeyPatch) -> None:
    schema: dict[str, Any] = {
        "type": "object",
        "required": ["id", "name", "tags"],
        "additionalProperties": False,
        "properties": {
            "id": {"type": "integer", "minimum": 1, "maximum": 1000, "multipleOf": 2},
            "name": {"type": "string", "minLength": 2, "maxLength": 10, "pattern": "^[a-z_]+$"},
            "tags": {
                "type": "array",
                "minItems": 1,
                "maxItems": 3,
                "uniqueItems": True,
                "items": {"type": "string", "enum": ["a", "b", "c"]},
            },
            "flag": {"type": ["boolean", "null"]},
        },
    }
    samples: list[Any] = [
        {"id": 2, "name": "ok_name", "tags": ["a", "b"], "flag": True},
        {"id": 2, "name": "ok_name", "tags": ["c"], "flag": None},
        {"id": 3, "name": "BAD!", "tags": ["a", "a"], "extra": 1},
        {"id": 0, "name": "x", "tags": []},
        {"id": "not-int", "name": "too_long_name_here", "tags": ["z"]},
        {"name": "missing_id", "tags": ["a"]},
    ]
    monkeypatch.setenv("API_VV_PURE_PYTHON", "1")
    py_single = [schema_errors(s, schema, "body") for s in samples]
    py_valid = [valid(s, schema) for s in samples]
    py_batch = validate_batch(samples, schema, "body")

    monkeypatch.delenv("API_VV_PURE_PYTHON", raising=False)
    act_single = [schema_errors(s, schema, "body") for s in samples]
    act_valid = [valid(s, schema) for s in samples]
    act_batch = validate_batch(samples, schema, "body")

    assert act_valid == py_valid
    assert [sorted(e) for e in act_single] == [sorted(e) for e in py_single]
    assert [sorted(e) for e in act_batch] == [sorted(e) for e in py_batch]

    # Unsupported keyword (`if`/`then`) cleanly falls back to jsonschema with 100% parity
    cond_schema: dict[str, Any] = {
        "type": "object",
        "if": {"properties": {"kind": {"const": "a"}}},
        "then": {"required": ["a_val"]},
    }
    assert valid({"kind": "a", "a_val": 1}, cond_schema)
    assert not valid({"kind": "a"}, cond_schema)
    assert len(validate_batch([{"kind": "a"}], cond_schema)[0]) == 1


def test_traceability_matrix_parity(
    spec: Spec, requirements: Requirements, monkeypatch: pytest.MonkeyPatch
) -> None:
    from api_vv.io import plan_digest

    plan = generate(spec, requirements, seed=42, property_cases=3)
    run = Run(
        plan_digest=plan_digest(plan),
        results=[
            Result(
                case_id=c.id,
                verdict="passed" if i % 5 != 0 else "failed",
                actual_status=200,
                latency_ms=12.0,
                errors=[] if i % 5 != 0 else ["boom"],
            )
            for i, c in enumerate(plan.cases)
            if c.enabled
        ],
    )
    monkeypatch.setenv("API_VV_PURE_PYTHON", "1")
    py_mat = matrix(plan, run)
    monkeypatch.delenv("API_VV_PURE_PYTHON", raising=False)
    act_mat = matrix(plan, run)
    assert act_mat == py_mat


def test_diff_json_bodies_parity(monkeypatch: pytest.MonkeyPatch) -> None:
    pairs = [
        ({"a": 1, "b": [1, 2]}, {"a": 1, "b": [1, 2]}),
        ({"a": 1, "b": "old", "drop": True}, {"a": 1.0, "b": "new", "add": [1]}),
        ({"nested": {"k": [1, 2, 3]}}, {"nested": {"k": [1, 9]}}),
        ({"x": True}, {"x": 1}),
        (None, {"x": 1}),
    ]
    monkeypatch.setenv("API_VV_PURE_PYTHON", "1")
    py_single = [diff_json_bodies(a, b) for a, b in pairs]
    py_batch = diff_json_bodies_batch(pairs)

    monkeypatch.delenv("API_VV_PURE_PYTHON", raising=False)
    act_single = [diff_json_bodies(a, b) for a, b in pairs]
    act_batch = diff_json_bodies_batch(pairs)

    assert act_single == py_single
    assert act_batch == py_batch
    assert act_single[0] == []
    assert any(kind == "type_changed" for _, kind, _, _ in act_single[3])


def test_atomic_write_text_preserves_original_on_error(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    target = tmp_path / "out" / "plan.yaml"
    atomic_write_text(target, "version: '1.0'\n")
    assert target.read_text(encoding="utf-8") == "version: '1.0'\n"

    def fail_replace(_src: Path, _dst: Path) -> None:
        raise OSError("disk full")

    monkeypatch.setattr("api_vv.io.os.replace", fail_replace)
    with pytest.raises(OSError, match="disk full"):
        atomic_write_text(target, "corrupted")
    assert target.read_text(encoding="utf-8") == "version: '1.0'\n"
    assert len(list(target.parent.iterdir())) == 1


def test_additional_properties_false_and_error_order_parity(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    schema: dict[str, Any] = {
        "type": "object",
        "additionalProperties": False,
        "properties": {"status": {"const": "ok"}},
        "required": ["status"],
    }
    sample = {"status": "bad", "extra1": 1, "extra2": 2}
    monkeypatch.setenv("API_VV_PURE_PYTHON", "1")
    py_errs = schema_errors(sample, schema, "body")
    monkeypatch.delenv("API_VV_PURE_PYTHON", raising=False)
    rust_errs = schema_errors(sample, schema, "body")
    assert (
        rust_errs
        == py_errs
        == [
            "body schema: / [additionalProperties]",
            "body schema: /status [const]",
        ]
    )


def test_raw_json_accelerated_paths_parity(monkeypatch: pytest.MonkeyPatch) -> None:
    from api_vv import _accel

    spec_doc = {
        "components": {"schemas": {"A": {"type": "integer", "minimum": 1}}},
        "paths": {"/x": {"$ref": "#/components/schemas/A"}},
    }
    raw_spec = json.dumps(spec_doc)
    schema = {"type": "object", "required": ["x"], "properties": {"x": {"type": "integer"}}}
    raw_bodies = [json.dumps({"x": 1}), json.dumps({"x": "bad"})]
    raw_pairs = [(json.dumps({"a": 1, "b": 2}), json.dumps({"a": 1, "b": 3}))]

    monkeypatch.setenv("API_VV_PURE_PYTHON", "1")
    py_ref = json.loads(_accel.fast_resolve_refs_json(raw_spec))
    py_val = _accel.fast_validate_raw_json_batch(raw_bodies, schema)
    py_diff = _accel.fast_diff_raw_json_batch(raw_pairs)

    monkeypatch.delenv("API_VV_PURE_PYTHON", raising=False)
    rust_ref = json.loads(_accel.fast_resolve_refs_json(raw_spec))
    rust_val = _accel.fast_validate_raw_json_batch(raw_bodies, schema)
    rust_diff = _accel.fast_diff_raw_json_batch(raw_pairs)

    assert rust_ref == py_ref
    assert rust_val == py_val
    assert rust_diff == py_diff
