"""Optional Rust accelerator (``vv_fast``) with 100% parity pure-Python fallback.

Set ``API_VV_PURE_PYTHON=1`` to force the pure-Python backend (used by parity tests and
benchmarks).
"""

from __future__ import annotations

import copy
import importlib
import json
import os
from collections.abc import Sequence
from functools import lru_cache
from typing import Any
from urllib.parse import unquote

from jsonschema import Draft202012Validator, FormatChecker

from api_vv.models import Schema

try:
    _vv_fast: Any = importlib.import_module("vv_fast")
except ImportError:
    _vv_fast = None

REF_ANNOTATIONS = frozenset(
    {
        "summary",
        "description",
        "title",
        "deprecated",
        "readOnly",
        "writeOnly",
        "example",
        "examples",
        "default",
        "externalDocs",
        "$comment",
    }
)


def using_rust() -> bool:
    """Return True when the native ``vv_fast`` extension is loaded and enabled."""
    return _vv_fast is not None and os.environ.get("API_VV_PURE_PYTHON", "").strip() not in {
        "1",
        "true",
        "TRUE",
        "yes",
    }


def py_resolve_refs(document: dict[str, Any]) -> dict[str, Any]:
    """Resolve internal JSON Pointer ``$ref``s with memoization and cycle detection."""
    is_oa31 = str(document.get("openapi", "")).startswith("3.1")
    memo: dict[str, Any] = {}

    def visit(value: Any, stack: tuple[str, ...] = ()) -> Any:
        if isinstance(value, list):
            return [visit(item, stack) for item in value]
        if not isinstance(value, dict):
            return value
        if "$ref" not in value:
            return {key: visit(item, stack) for key, item in value.items()}
        ref = value["$ref"]
        if not isinstance(ref, str) or not ref.startswith("#/"):
            raise ValueError(f"only local document $refs are supported: {ref!r}")
        if ref in stack:
            raise ValueError(f"recursive $ref is unsupported: {ref}")
        if ref in memo:
            resolved = copy.deepcopy(memo[ref])
        else:
            target: Any = document
            try:
                for part in unquote(ref[2:]).split("/"):
                    key = part.replace("~1", "/").replace("~0", "~")
                    target = target[int(key)] if isinstance(target, list) else target[key]
            except (KeyError, IndexError, TypeError, ValueError) as exc:
                raise ValueError(f"unresolved local $ref: {ref}") from exc
            resolved = visit(target, (*stack, ref))
            memo[ref] = copy.deepcopy(resolved)
        siblings = {key: visit(item, stack) for key, item in value.items() if key != "$ref"}
        if siblings:
            if not isinstance(resolved, dict):
                raise ValueError("$ref siblings require an object target")
            if is_oa31:
                if all(key in REF_ANNOTATIONS or key.startswith("x-") for key in siblings):
                    return {**resolved, **siblings}
                return {"allOf": [resolved, siblings]}
        return resolved

    out: dict[str, Any] = visit(document)
    return out


def fast_resolve_refs(doc: dict[str, Any]) -> dict[str, Any]:
    if using_rust():
        try:
            resolved: dict[str, Any] = _vv_fast.resolve_refs_py(doc)
        except TypeError:
            return py_resolve_refs(doc)
        return resolved
    return py_resolve_refs(doc)


def fast_resolve_refs_json(doc_json: str) -> str:
    """Resolve internal ``$ref``s directly on raw JSON text (zero Python dict overhead)."""
    if using_rust():
        result: str = _vv_fast.resolve_refs_json(doc_json)
        return result
    return json.dumps(
        py_resolve_refs(json.loads(doc_json)),
        separators=(",", ":"),
        ensure_ascii=False,
        allow_nan=False,
    )


def py_has_unresolved_refs(node: Any) -> bool:
    if isinstance(node, dict):
        if any(key in node for key in ("$ref", "$dynamicRef", "$recursiveRef", "$id")):
            return True
        return any(py_has_unresolved_refs(v) for v in node.values())
    if isinstance(node, list):
        return any(py_has_unresolved_refs(item) for item in node)
    return False


def fast_has_unresolved_refs(node: Any) -> bool:
    return py_has_unresolved_refs(node)


@lru_cache(maxsize=512)
def _cached_validator_from_json(schema_json: str) -> Draft202012Validator:
    schema: Schema = json.loads(schema_json)
    return Draft202012Validator(schema, format_checker=FormatChecker())


def _cached_validator(schema: Schema) -> Draft202012Validator:
    try:
        key = json.dumps(schema, separators=(",", ":"), allow_nan=False)
    except (TypeError, ValueError):
        return Draft202012Validator(schema, format_checker=FormatChecker())
    return _cached_validator_from_json(key)


def py_schema_errors(value: Any, schema: Schema, label: str) -> list[str]:
    return [
        f"{label} schema: /{'/'.join(map(str, error.absolute_path))} [{error.validator}]"
        for error in _cached_validator(schema).iter_errors(value)
    ]


def fast_schema_errors(value: Any, schema: Schema, label: str) -> list[str]:
    if using_rust():
        try:
            res: list[str] | None = _vv_fast.validate_schema_py(value, schema, label, False)
        except (TypeError, ValueError):
            return py_schema_errors(value, schema, label)
        if res is not None:
            return res
    return py_schema_errors(value, schema, label)


def fast_is_valid(value: Any, schema: Schema) -> bool:
    if using_rust():
        try:
            res: list[str] | None = _vv_fast.validate_schema_py(value, schema, "body", True)
        except (TypeError, ValueError):
            return bool(_cached_validator(schema).is_valid(value))
        if res is not None:
            return len(res) == 0
    return bool(_cached_validator(schema).is_valid(value))


def py_validate_schema_batch(
    values: Sequence[Any], schema: Schema, label: str = "body"
) -> list[list[str]]:
    validator = _cached_validator(schema)
    return [
        [
            f"{label} schema: /{'/'.join(map(str, error.absolute_path))} [{error.validator}]"
            for error in validator.iter_errors(value)
        ]
        for value in values
    ]


def fast_validate_schema_batch(
    values: Sequence[Any], schema: Schema, label: str = "body"
) -> list[list[str]]:
    if using_rust():
        val_list = values if isinstance(values, list) else list(values)
        try:
            res: list[list[str]] | None = _vv_fast.validate_schema_batch_py(val_list, schema, label)
        except (TypeError, ValueError):
            return py_validate_schema_batch(values, schema, label)
        if res is not None:
            return res
    return py_validate_schema_batch(values, schema, label)


def fast_validate_raw_json_batch(
    raw_bodies: Sequence[str], schema: Schema, label: str = "body"
) -> list[list[str]]:
    """Validate raw HTTP JSON response bodies in parallel without Python JSON decoding."""
    if using_rust():
        try:
            sch_json = json.dumps(schema, allow_nan=False)
            res: list[list[str]] | None = _vv_fast.validate_schema_batch_json(
                list(raw_bodies), sch_json, label
            )
        except (TypeError, ValueError):
            return py_validate_schema_batch([json.loads(b) for b in raw_bodies], schema, label)
        if res is not None:
            return res
    return py_validate_schema_batch([json.loads(b) for b in raw_bodies], schema, label)


def py_build_traceability_matrix(payload: dict[str, Any]) -> dict[str, Any]:
    """O(R + C) inverted-index traceability matrix builder and gap analyzer."""
    cases: list[dict[str, Any]] = payload["cases"]
    requirements: list[dict[str, Any]] = payload["requirements"]
    operations: list[str] = payload["operations"]
    verdicts_map: dict[str, str] = payload["verdicts"]

    req_to_cases: dict[str, list[dict[str, Any]]] = {}
    untraced_tests: list[str] = []
    for case in cases:
        rids = case["requirement_ids"]
        if not rids:
            untraced_tests.append(case["id"])
        else:
            for rid in rids:
                req_to_cases.setdefault(rid, []).append(case)

    mapped_ops: set[str] = set()
    rows: list[dict[str, Any]] = []
    for req in requirements:
        for cover in req["covers"]:
            mapped_ops.add(cover["operation_id"])
        matched_cases = req_to_cases.get(req["id"], [])
        case_ids: list[str] = []
        verdicts_out: list[tuple[str, str]] = []
        any_failed = False
        any_passed = False
        all_enabled_passed = True
        passed_op_resp: set[tuple[str, str]] = set()
        passed_op_resp_check: set[tuple[str, str, str]] = set()
        for c in matched_cases:
            cid = c["id"]
            verdict = verdicts_map.get(cid, "not run")
            case_ids.append(cid)
            verdicts_out.append((cid, verdict))
            if verdict == "failed":
                any_failed = True
            if verdict == "passed":
                any_passed = True
                passed_op_resp.add((c["operation_id"], c["expected_status"]))
                for chk in c["checks"]:
                    passed_op_resp_check.add((c["operation_id"], c["expected_status"], chk))
            elif c["enabled"]:
                all_enabled_passed = False

        if any_failed:
            status = "failed"
        elif not any_passed:
            status = "not covered"
        else:
            covered = all(
                (
                    (cover["operation_id"], resp) in passed_op_resp
                    if not cover["checks"]
                    else all(
                        (cover["operation_id"], resp, chk) in passed_op_resp_check
                        for chk in cover["checks"]
                    )
                )
                for cover in req["covers"]
                for resp in cover["responses"]
            )
            status = "verified" if (covered and all_enabled_passed) else "partially covered"

        rows.append(
            {
                "requirement_id": req["id"],
                "status": status,
                "case_ids": case_ids,
                "verdicts": verdicts_out,
            }
        )

    return {
        "rows": rows,
        "untraced_tests": untraced_tests,
        "operations_without_requirements": sorted(set(operations) - mapped_ops),
    }


def fast_build_traceability_matrix(payload: dict[str, Any]) -> dict[str, Any]:
    if using_rust():
        reqs = [
            (
                r["id"],
                r["verification_method"],
                [(c["operation_id"], c["responses"], c["checks"]) for c in r["covers"]],
            )
            for r in payload["requirements"]
        ]
        cases = [
            (
                c["id"],
                c["operation_id"],
                c["expected_status"],
                bool(c["enabled"]),
                c["checks"],
                c["requirement_ids"],
            )
            for c in payload["cases"]
        ]
        rows_raw, untraced_tests, ops_without = _vv_fast.build_traceability_matrix_native(
            reqs,
            cases,
            payload["operations"],
            payload["verdicts"],
        )
        return {
            "rows": [
                {
                    "requirement_id": r[0],
                    "status": r[1],
                    "case_ids": r[2],
                    "verdicts": r[3],
                }
                for r in rows_raw
            ],
            "untraced_tests": untraced_tests,
            "operations_without_requirements": ops_without,
        }
    return py_build_traceability_matrix(payload)


def py_trace_cases_batch(payload: dict[str, Any]) -> list[list[str]]:
    """O(1) inverted-index requirement matcher across all generated cases."""
    wildcard_index: dict[tuple[str, str], list[str]] = {}
    check_index: dict[tuple[str, str, str], list[str]] = {}
    for req in payload["requirements"]:
        if req["verification_method"] not in {"test", "demonstration"}:
            continue
        rid = req["id"]
        for cover in req["covers"]:
            op_id = cover["operation_id"]
            checks = cover["checks"]
            for resp in cover["responses"]:
                if not checks:
                    wildcard_index.setdefault((op_id, resp), []).append(rid)
                else:
                    for chk in checks:
                        check_index.setdefault((op_id, resp, chk), []).append(rid)

    out: list[list[str]] = []
    for case in payload["cases"]:
        op_id = case["operation_id"]
        resp = case["expected_status"]
        matched: set[str] = set(wildcard_index.get((op_id, resp), ()))
        for chk in case["checks"]:
            matched.update(check_index.get((op_id, resp, chk), ()))
        out.append(sorted(matched))
    return out


def fast_trace_cases_batch(payload: dict[str, Any]) -> list[list[str]]:
    if using_rust():
        reqs = [
            (
                r["id"],
                r["verification_method"],
                [(c["operation_id"], c["responses"], c["checks"]) for c in r["covers"]],
            )
            for r in payload["requirements"]
        ]
        cases = [(c["operation_id"], c["expected_status"], c["checks"]) for c in payload["cases"]]
        result: list[list[str]] = _vv_fast.trace_cases_batch_native(reqs, cases)
        return result
    return py_trace_cases_batch(payload)


BodyDiffEntry = tuple[str, str, str | None, str | None]


def _py_kind(v: Any) -> str:
    if v is None:
        return "null"
    if isinstance(v, bool):
        return "boolean"
    if isinstance(v, (int, float)):
        return "number"
    if isinstance(v, str):
        return "string"
    if isinstance(v, list):
        return "array"
    return "object"


def _py_json_equal(a: Any, b: Any) -> bool:
    if type(a) is bool or type(b) is bool:
        return type(a) is type(b) and a == b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return bool(a == b)
    if type(a) is not type(b):
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(_py_json_equal(x, y) for x, y in zip(a, b, strict=True))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(_py_json_equal(a[k], b[k]) for k in a)
    return bool(a == b)


def _py_compact(v: Any) -> str:
    return json.dumps(v, separators=(",", ":"), ensure_ascii=False, allow_nan=False)


def _py_diff_values(old: Any, new: Any, path: str, out: list[BodyDiffEntry]) -> None:
    if _py_json_equal(old, new):
        return
    if _py_kind(old) != _py_kind(new):
        out.append((path, "type_changed", _py_compact(old), _py_compact(new)))
        return
    if isinstance(old, dict) and isinstance(new, dict):
        for key in sorted(set(old) | set(new)):
            escaped = key.replace("~", "~0").replace("/", "~1")
            child = f"/{escaped}" if path == "/" else f"{path}/{escaped}"
            if key not in old:
                out.append((child, "added", None, _py_compact(new[key])))
            elif key not in new:
                out.append((child, "removed", _py_compact(old[key]), None))
            else:
                _py_diff_values(old[key], new[key], child, out)
        return
    if isinstance(old, list) and isinstance(new, list):
        for idx in range(max(len(old), len(new))):
            child = f"/{idx}" if path == "/" else f"{path}/{idx}"
            if idx >= len(old):
                out.append((child, "added", None, _py_compact(new[idx])))
            elif idx >= len(new):
                out.append((child, "removed", _py_compact(old[idx]), None))
            else:
                _py_diff_values(old[idx], new[idx], child, out)
        return
    out.append((path, "changed", _py_compact(old), _py_compact(new)))


def py_diff_json_bodies(old: Any, new: Any) -> list[BodyDiffEntry]:
    out: list[BodyDiffEntry] = []
    _py_diff_values(old, new, "/", out)
    return out


def fast_diff_json_bodies(old: Any, new: Any) -> list[BodyDiffEntry]:
    if using_rust():
        try:
            entries: list[BodyDiffEntry] = _vv_fast.diff_py_bodies(old, new)
        except (TypeError, ValueError):
            return py_diff_json_bodies(old, new)
        return entries
    return py_diff_json_bodies(old, new)


def fast_diff_json_bodies_batch(pairs: Sequence[tuple[Any, Any]]) -> list[list[BodyDiffEntry]]:
    if using_rust():
        pair_list = pairs if isinstance(pairs, list) else list(pairs)
        try:
            entries: list[list[BodyDiffEntry]] = _vv_fast.diff_py_bodies_batch(pair_list)
        except (TypeError, ValueError):
            return [py_diff_json_bodies(a, b) for a, b in pairs]
        return entries
    return [py_diff_json_bodies(a, b) for a, b in pairs]


def fast_diff_raw_json_batch(pairs: Sequence[tuple[str, str]]) -> list[list[BodyDiffEntry]]:
    """Diff raw JSON response body pairs in parallel across CPU cores."""
    if using_rust():
        entries: list[list[BodyDiffEntry]] = _vv_fast.diff_json_bodies_batch(list(pairs))
        return entries
    return [py_diff_json_bodies(json.loads(a), json.loads(b)) for a, b in pairs]
