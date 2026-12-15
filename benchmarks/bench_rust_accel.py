"""Reproducible BEFORE (Python) vs AFTER (Rust ``vv_fast``) benchmark suite.

Measures realistic large API V&V workloads across all four accelerated subsystems:
1. OpenAPI 3.1 ``$ref`` DAG resolution (150 operations, nested component refs)
2. JSON-Schema 2020-12 contract validation (5,000 response bodies, both Python dicts and raw JSON)
3. Requirements-to-endpoint traceability matrix & gap analysis (500 requirements x 5,000 cases)
4. Case-to-requirement structural trace matching (500 requirements x 5,000 cases)
5. Structural JSON response-body diffing (2,500 response body pairs, dicts and raw JSON)
"""

from __future__ import annotations

import json
import os
import statistics
import time
from collections.abc import Callable
from typing import Any

from api_vv import _accel
from api_vv.diff import diff_json_bodies_batch
from api_vv.execute import validate_batch
from api_vv.spec import resolve_refs


def _legacy_o_rc_traceability(payload: dict[str, Any]) -> dict[str, Any]:
    """Pre-audit O(R x C) traceability matrix builder (exact pre-Ponytail algorithm)."""
    cases: list[dict[str, Any]] = payload["cases"]
    requirements: list[dict[str, Any]] = payload["requirements"]
    operations: list[str] = payload["operations"]
    verdicts_map: dict[str, str] = payload["verdicts"]
    rows = []
    for req in requirements:
        matching = [c for c in cases if req["id"] in c["requirement_ids"]]
        verdicts_out = [(c["id"], verdicts_map.get(c["id"], "not run")) for c in matching]
        passed = [c for c in matching if verdicts_map.get(c["id"]) == "passed"]
        any_failed = any(verdicts_map.get(c["id"]) == "failed" for c in matching)
        all_enabled_passed = all(
            verdicts_map.get(c["id"]) == "passed" for c in matching if c["enabled"]
        )
        if any_failed:
            status = "failed"
        elif not passed:
            status = "not covered"
        else:
            covered = all(
                any(
                    c["operation_id"] == cover["operation_id"]
                    and c["expected_status"] == resp
                    and (not cover["checks"] or chk in c["checks"])
                    for c in passed
                )
                for cover in req["covers"]
                for resp in cover["responses"]
                for chk in (cover["checks"] or [""])
            )
            status = "verified" if (covered and all_enabled_passed) else "partially covered"
        rows.append(
            {
                "requirement_id": req["id"],
                "status": status,
                "case_ids": [c["id"] for c in matching],
                "verdicts": verdicts_out,
            }
        )
    mapped_ops = {c["operation_id"] for r in requirements for c in r["covers"]}
    return {
        "rows": rows,
        "untraced_tests": [c["id"] for c in cases if not c["requirement_ids"]],
        "operations_without_requirements": sorted(set(operations) - mapped_ops),
    }


def _legacy_o_crk_trace_cases(payload: dict[str, Any]) -> list[list[str]]:
    """Pre-audit O(C x R x K) case-to-requirement matcher (exact pre-Ponytail algorithm)."""
    requirements: list[dict[str, Any]] = payload["requirements"]
    out: list[list[str]] = []
    for case in payload["cases"]:
        op_id = case["operation_id"]
        resp = case["expected_status"]
        checks = set(case["checks"])
        matched = sorted(
            {
                req["id"]
                for req in requirements
                if req["verification_method"] in {"test", "demonstration"}
                for cover in req["covers"]
                if cover["operation_id"] == op_id
                and resp in cover["responses"]
                and (not cover["checks"] or bool(checks & set(cover["checks"])))
            }
        )
        out.append(matched)
    return out


def _build_large_spec(n_ops: int = 150) -> dict[str, Any]:
    schemas: dict[str, Any] = {
        "Error": {
            "type": "object",
            "required": ["code", "message"],
            "additionalProperties": False,
            "properties": {
                "code": {"type": "string", "minLength": 2, "maxLength": 32},
                "message": {"type": "string", "minLength": 1},
            },
        },
        "Meta": {
            "type": "object",
            "required": ["request_id", "version"],
            "properties": {
                "request_id": {"type": "string", "pattern": "^[a-z0-9-]+$"},
                "version": {"type": "integer", "minimum": 1},
            },
        },
        "Tag": {
            "type": "object",
            "required": ["key", "value"],
            "properties": {"key": {"type": "string"}, "value": {"type": "string"}},
        },
    }
    for i in range(40):
        schemas[f"Item{i}"] = {
            "type": "object",
            "required": ["id", "name", "meta", "tags"],
            "properties": {
                "id": {"type": "integer", "minimum": 1},
                "name": {"type": "string", "minLength": 1, "maxLength": 64},
                "meta": {"$ref": "#/components/schemas/Meta"},
                "tags": {"type": "array", "items": {"$ref": "#/components/schemas/Tag"}},
            },
        }
    paths: dict[str, Any] = {}
    for i in range(n_ops):
        ref_name = f"Item{i % 40}"
        paths[f"/resources/{i}"] = {
            "get": {
                "operationId": f"getResource{i}",
                "responses": {
                    "200": {
                        "description": "ok",
                        "content": {
                            "application/json": {
                                "schema": {"$ref": f"#/components/schemas/{ref_name}"}
                            }
                        },
                    },
                    "400": {
                        "description": "bad",
                        "content": {
                            "application/json": {"schema": {"$ref": "#/components/schemas/Error"}}
                        },
                    },
                },
            }
        }
    return {
        "openapi": "3.1.0",
        "info": {"title": "Bench", "version": "1.0"},
        "components": {"schemas": schemas},
        "paths": paths,
    }


def _build_contract_workload(n_bodies: int = 5000) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    schema: dict[str, Any] = {
        "type": "object",
        "required": ["id", "name", "status", "score", "tags", "meta"],
        "additionalProperties": False,
        "properties": {
            "id": {"type": "integer", "minimum": 1, "maximum": 1_000_000},
            "name": {"type": "string", "minLength": 3, "maxLength": 48, "pattern": "^[a-z0-9_-]+$"},
            "status": {"type": "string", "enum": ["active", "pending", "archived"]},
            "score": {"type": "number", "minimum": 0.0, "maximum": 100.0},
            "tags": {
                "type": "array",
                "minItems": 1,
                "maxItems": 6,
                "uniqueItems": True,
                "items": {"type": "string", "minLength": 2, "maxLength": 16},
            },
            "meta": {
                "type": "object",
                "required": ["region", "retries"],
                "properties": {
                    "region": {"type": "string", "enum": ["us", "eu", "ap"]},
                    "retries": {"type": "integer", "minimum": 0, "maximum": 5},
                },
            },
        },
    }
    bodies: list[dict[str, Any]] = []
    for i in range(n_bodies):
        if i % 5 == 0:
            bodies.append(
                {
                    "id": 0,
                    "name": "INVALID!!",
                    "status": "unknown",
                    "score": 150.0,
                    "tags": ["dup", "dup"],
                    "meta": {"region": "xx", "retries": 9},
                    "extra": True,
                }
            )
        else:
            bodies.append(
                {
                    "id": i + 1,
                    "name": f"widget_{i}",
                    "status": ("active", "pending", "archived")[i % 3],
                    "score": float((i * 17) % 100),
                    "tags": [f"t{i % 7}", f"g{(i + 1) % 7}"],
                    "meta": {"region": ("us", "eu", "ap")[i % 3], "retries": i % 4},
                }
            )
    return schema, bodies


def _build_traceability_workload(n_reqs: int = 500, n_cases: int = 5000) -> dict[str, Any]:
    operations = [f"op_{i}" for i in range(100)]
    requirements = [
        {
            "id": f"REQ-{i:04d}",
            "verification_method": "test",
            "covers": [
                {
                    "operation_id": operations[i % 90],
                    "responses": ["200", "400"],
                    "checks": ["valid", "boundary"],
                },
                {
                    "operation_id": operations[(i + 1) % 90],
                    "responses": ["201"],
                    "checks": [],
                },
            ],
        }
        for i in range(n_reqs)
    ]
    cases = [
        {
            "id": f"case-{i:05d}",
            "operation_id": operations[i % 90],
            "expected_status": ("200", "400", "201")[i % 3],
            "enabled": True,
            "checks": ["valid"] if i % 2 == 0 else ["boundary"],
            "requirement_ids": [f"REQ-{i % n_reqs:04d}", f"REQ-{(i + 7) % n_reqs:04d}"]
            if i % 25 != 0
            else [],
        }
        for i in range(n_cases)
    ]
    verdicts = {
        c["id"]: ("passed" if idx % 10 != 0 else "failed" if idx % 20 == 0 else "skipped")
        for idx, c in enumerate(cases)
        if idx % 30 != 0
    }
    return {
        "requirements": requirements,
        "cases": cases,
        "operations": operations,
        "verdicts": verdicts,
    }


def _build_diff_workload(n_pairs: int = 2500) -> list[tuple[dict[str, Any], dict[str, Any]]]:
    pairs: list[tuple[dict[str, Any], dict[str, Any]]] = []
    for i in range(n_pairs):
        old = {
            "id": i,
            "name": f"service-{i}",
            "metrics": {"p50": 12.5, "p95": 45.0, "p99": 98.0, "errors": 0},
            "endpoints": [{"path": f"/v1/items/{j}", "status": 200, "ok": True} for j in range(6)],
            "headers": {"content-type": "application/json", "x-version": "1.0"},
        }
        new = {
            "id": i,
            "name": f"service-{i}",
            "metrics": {
                "p50": 12.5,
                "p95": 45.0,
                "p99": 105.0 if i % 3 == 0 else 98.0,
                "errors": i % 2,
            },
            "endpoints": [
                {
                    "path": f"/v1/items/{j}",
                    "status": 201 if (i % 4 == 0 and j == 2) else 200,
                    "ok": True,
                }
                for j in range(6)
            ],
            "headers": {"content-type": "application/json", "x-version": "1.1"},
        }
        pairs.append((old, new))
    return pairs


def _median_ms(fn: Callable[[], Any], repeats: int = 5) -> float:
    fn()  # warmup
    samples: list[float] = []
    for _ in range(repeats):
        t0 = time.perf_counter()
        fn()
        samples.append((time.perf_counter() - t0) * 1000.0)
    return statistics.median(samples)


def main() -> None:
    if not _accel.using_rust():
        raise SystemExit("vv_fast Rust extension is not installed or disabled.")

    spec_doc = _build_large_spec()
    spec_raw_json = json.dumps(spec_doc)
    schema, bodies = _build_contract_workload()
    raw_bodies = [json.dumps(b) for b in bodies]
    trace_payload = _build_traceability_workload()
    diff_pairs = _build_diff_workload()
    raw_diff_pairs = [(json.dumps(a), json.dumps(b)) for a, b in diff_pairs]

    results: list[dict[str, Any]] = []

    def measure(
        name: str,
        before_fn: Callable[[], Any],
        after_fn: Callable[[], Any],
        repeats: int = 5,
    ) -> None:
        os.environ["API_VV_PURE_PYTHON"] = "1"
        before_res = before_fn()
        py_ms = _median_ms(before_fn, repeats=repeats)
        os.environ.pop("API_VV_PURE_PYTHON", None)
        after_res = after_fn()
        rust_ms = _median_ms(after_fn, repeats=repeats)
        assert before_res == after_res, f"Parity mismatch in {name}!"
        speedup = py_ms / rust_ms if rust_ms > 0 else float("inf")
        results.append(
            {
                "workload": name,
                "before_ms": round(py_ms, 2),
                "after_ms": round(rust_ms, 2),
                "speedup": round(speedup, 2),
            }
        )

    measure(
        "OpenAPI $ref DAG resolve (150 ops, Python dict)",
        lambda: resolve_refs(spec_doc),
        lambda: resolve_refs(spec_doc),
    )
    measure(
        "OpenAPI $ref DAG resolve (150 ops, raw JSON)",
        lambda: _accel.fast_resolve_refs_json(spec_raw_json),
        lambda: _accel.fast_resolve_refs_json(spec_raw_json),
    )
    measure(
        "JSON-Schema 2020-12 validate (5,000 Python dicts)",
        lambda: validate_batch(bodies, schema),
        lambda: validate_batch(bodies, schema),
    )
    measure(
        "JSON-Schema 2020-12 validate (5,000 raw HTTP JSON)",
        lambda: _accel.fast_validate_raw_json_batch(raw_bodies, schema),
        lambda: _accel.fast_validate_raw_json_batch(raw_bodies, schema),
    )
    measure(
        "Traceability matrix (500 reqs x 5,000 cases, vs O(R*C))",
        lambda: _legacy_o_rc_traceability(trace_payload),
        lambda: _accel.fast_build_traceability_matrix(trace_payload),
    )
    measure(
        "Case-to-req trace (500 reqs x 5,000 cases, vs O(C*R*K))",
        lambda: _legacy_o_crk_trace_cases(trace_payload),
        lambda: _accel.fast_trace_cases_batch(trace_payload),
    )
    measure(
        "Structural JSON body diff (2,500 Python dict pairs)",
        lambda: diff_json_bodies_batch(diff_pairs),
        lambda: diff_json_bodies_batch(diff_pairs),
    )
    measure(
        "Structural JSON body diff (2,500 raw JSON pairs)",
        lambda: _accel.fast_diff_raw_json_batch(raw_diff_pairs),
        lambda: _accel.fast_diff_raw_json_batch(raw_diff_pairs),
    )

    print(f"{'Workload':<56} | {'Before (ms)':>11} | {'After (ms)':>10} | {'Speedup':>8}")
    print("-" * 95)
    for r in results:
        print(
            f"{r['workload']:<56} | {r['before_ms']:>11.2f} | "
            f"{r['after_ms']:>10.2f} | {r['speedup']:>7.1f}x"
        )
    print("\nBENCH_JSON=" + json.dumps(results))


if __name__ == "__main__":
    main()
