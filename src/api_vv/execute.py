"""Bounded asynchronous execution and documented-response validation."""

from __future__ import annotations

import asyncio
import base64
import json
import os
import re
import secrets
import time
from collections.abc import Sequence
from typing import Any
from urllib.parse import quote

import httpx

from api_vv._accel import fast_has_unresolved_refs, fast_schema_errors, fast_validate_schema_batch
from api_vv.generate import case_problems, trace_cases
from api_vv.io import check_base_url, plan_digest, scalar, unsafe_path
from api_vv.models import (
    Case,
    Config,
    Operation,
    Plan,
    Result,
    Run,
    Schema,
    SecurityScheme,
    Spec,
)
from api_vv.spec import is_json, media_type, types_of, validate_requirements

# Sent by ``auth: invalid`` cases: well-formed for the scheme, never a real credential.
# The suffix is random per run, so a service (or a test double) cannot pass by allowlisting a
# value this project publishes; the prefix keeps the fake recognizable in service logs.
INVALID_CREDENTIAL_PREFIX = "api-vv-invalid-"
INVALID_CREDENTIAL = INVALID_CREDENTIAL_PREFIX + "credential"


def new_invalid_credential() -> str:
    """A fresh, scheme-shaped fake credential; one value is used for a whole run."""
    return INVALID_CREDENTIAL_PREFIX + secrets.token_hex(16)


def validate_plan(plan: Plan) -> None:
    validate_requirements(plan.requirements, plan.spec)
    if fast_has_unresolved_refs(plan.spec.model_dump(by_alias=True)):
        raise ValueError("plan schemas must be resolved locally before execution")
    # Plans are hand-edited, so re-check what the parser already enforced.
    for op in plan.spec.operations.values():
        if unsafe_path(op.path):
            raise ValueError(f"unsafe operation path: {op.path}")
    expected_links = trace_cases(plan.cases, plan.requirements)
    for case, expected_ids in zip(plan.cases, expected_links, strict=True):
        if case.enabled:
            problems = case_problems(case, plan.spec)
            if problems:
                raise ValueError(f"{case.id}: {'; '.join(problems)}")
        if expected_ids != sorted(case.requirement_ids):
            raise ValueError(f"{case.id}: trace links disagree with requirement coverage selectors")


def response_key(status: int, op: Operation) -> str | None:
    return next(
        (key for key in (str(status), f"{status // 100}XX", "default") if key in op.responses), None
    )


def schema_errors(value: Any, schema: Schema, label: str) -> list[str]:
    return fast_schema_errors(value, schema, label)


def validate_batch(values: Sequence[Any], schema: Schema, label: str = "body") -> list[list[str]]:
    """Validate a batch of response bodies against one schema (Rayon-parallel in Rust)."""
    return fast_validate_schema_batch(values, schema, label)


def header_value(value: str, schema: Schema) -> Any:
    kinds = types_of(schema)  # a nullable header declares ["integer", "null"]
    for kind, convert in (("integer", int), ("number", float)):
        if kind in kinds:
            try:
                return convert(value)
            except ValueError:
                # Not that kind of number: keep the text so validation reports the mismatch.
                continue
    if "boolean" in kinds and value.lower() in {"true", "false"}:
        return value.lower() == "true"
    return value


def validate_response(response: httpx.Response, case: Case, op: Operation) -> list[str]:
    errors: list[str] = []
    key = response_key(response.status_code, op)
    expected = case.expected_status
    status_matches = (
        str(response.status_code) == expected
        or (expected.endswith("XX") and str(response.status_code).startswith(expected[0]))
        or (expected == "default" and key == "default")
    )
    if not status_matches:
        errors.append(f"status: expected {expected}, got {response.status_code}")
    if key is None:
        return errors + ["response status is undocumented"]
    documented = op.responses[key]
    for name, header in documented.headers.items():
        value = response.headers.get(name)
        if value is None:
            if header.required:
                errors.append(f"missing response header: {name}")
        else:
            errors.extend(
                schema_errors(header_value(value, header.schema_), header.schema_, f"header {name}")
            )
    # A HEAD response carries the headers of the documented representation, never its body.
    if documented.content and op.method != "HEAD":
        received = response.headers.get("content-type", "")
        media = media_type(received)
        # Specs may document a media type with parameters or in another case. An exact key
        # wins, and of two keys that differ only by parameter the first documented one does.
        content: dict[str, Schema] = {}
        for key, value in documented.content.items():
            content.setdefault(media_type(key), value)
        schema = documented.content.get(received.strip(), content.get(media))
        if schema is None:
            schema = content.get(media.split("/")[0] + "/*", content.get("*/*"))
        if schema is None:
            errors.append("response content-type is missing or undocumented")
        elif is_json(media):
            try:
                errors.extend(schema_errors(response.json(), schema, "body"))
            except (ValueError, UnicodeDecodeError):
                errors.append("response body is not valid JSON")
        else:
            errors.extend(schema_errors(response.text, schema, "body"))
    elif response.content:
        errors.append("response body is undocumented")
    return errors


def credential_env(scheme_name: str, config: Config) -> str:
    """The environment variable that holds a scheme's credential; never the value itself."""
    default = "API_VV_AUTH_" + re.sub(r"[^A-Z0-9]", "_", scheme_name.upper())
    return config.credentials_env.get(scheme_name, default)


def apply_credential(
    scheme: SecurityScheme,
    secret: str,
    headers: dict[str, str],
    locations: dict[str, dict[str, str]],
) -> None:
    if not scheme.supported:
        raise ValueError("unsupported authentication scheme")
    if scheme.type == "apiKey" and scheme.location and scheme.name:
        key = scheme.name.lower() if scheme.location == "header" else scheme.name
        locations[scheme.location][key] = secret
    elif scheme.type == "http" and scheme.scheme == "basic":
        headers["authorization"] = "Basic " + base64.b64encode(secret.encode()).decode()
    else:
        headers["authorization"] = "Bearer " + secret


def request_parts(
    case: Case,
    op: Operation,
    spec: Spec,
    config: Config,
    *,
    invalid_credential: str | None = None,
) -> tuple[str, dict[str, str], dict[str, str], dict[str, str]]:
    path = op.path
    for name, value in case.parameters.get("path", {}).items():
        path = path.replace("{" + name + "}", quote(scalar(value), safe=""))
    if re.search(r"\{[^}]+\}", path):
        raise ValueError("unfilled path parameter")
    headers = {
        name.lower(): scalar(value) for name, value in case.parameters.get("header", {}).items()
    }
    query = {name: scalar(value) for name, value in case.parameters.get("query", {}).items()}
    cookies = {name: scalar(value) for name, value in case.parameters.get("cookie", {}).items()}
    locations = {"header": headers, "query": query, "cookie": cookies}
    if case.auth in {"omit", "invalid"}:
        for group in op.security:
            for name in group:
                scheme = spec.security_schemes[name]
                if scheme.type == "apiKey" and scheme.location and scheme.name:
                    key = scheme.name.lower() if scheme.location == "header" else scheme.name
                    locations[scheme.location].pop(key, None)
                else:
                    headers.pop("authorization", None)
        if case.auth == "invalid":
            secret = invalid_credential or new_invalid_credential()
            for name in next((group for group in op.security if group), {}):
                scheme = spec.security_schemes[name]
                basic = scheme.type == "http" and scheme.scheme == "basic"
                fake = f"api-vv:{secret}" if basic else secret
                apply_credential(scheme, fake, headers, locations)
        return path, headers, query, cookies
    if not op.security:
        return path, headers, query, cookies
    selected = next(
        (
            group
            for group in op.security
            if all(os.environ.get(credential_env(name, config), "") for name in group)
        ),
        None,
    )
    if selected is None:
        raise ValueError("missing configured credentials for operation security requirements")
    for name in selected:
        secret = os.environ[credential_env(name, config)]
        apply_credential(spec.security_schemes[name], secret, headers, locations)
    return path, headers, query, cookies


async def execute(
    plan: Plan,
    base_url: str,
    config: Config | None = None,
    transport: httpx.AsyncBaseTransport | None = None,
) -> Run:
    validate_plan(plan)
    config = config or Config()
    unknown = sorted(config.credentials_env.keys() - plan.spec.security_schemes.keys())
    if unknown:
        raise ValueError(f"unknown security scheme in credentials_env: {', '.join(unknown)}")
    used = sorted(
        {name for op in plan.spec.operations.values() for group in op.security for name in group}
    )
    by_env: dict[str, list[str]] = {}
    for name in used:
        by_env.setdefault(credential_env(name, config), []).append(name)
    for env, names in by_env.items():
        if len(names) > 1:
            # One variable for two schemes would silently send one scheme's secret as the other's.
            raise ValueError(
                f"security schemes {', '.join(names)} share {env}; set credentials_env"
            )
    check_base_url(base_url, "base URL")
    # One fake credential for the whole run: consistent evidence, still unguessable in advance.
    invalid_credential = new_invalid_credential()
    semaphore = asyncio.Semaphore(config.concurrency)
    requirements = {item.id: item for item in plan.requirements.requirements}
    limits = httpx.Limits(
        max_connections=max(config.concurrency * 2, 20),
        max_keepalive_connections=config.concurrency,
    )
    async with httpx.AsyncClient(
        timeout=config.timeout_seconds,
        limits=limits,
        transport=transport,
        follow_redirects=False,
        trust_env=False,
    ) as client:

        async def run_case(case: Case) -> Result:
            if not case.enabled:
                return Result(
                    case_id=case.id, verdict="skipped", errors=[case.review_reason or "disabled"]
                )
            op = plan.spec.operations[case.operation_id]
            try:
                path, headers, query, cookies = request_parts(
                    case, op, plan.spec, config, invalid_credential=invalid_credential
                )
            except ValueError as exc:
                return Result(case_id=case.id, verdict="failed", errors=[str(exc)])
            if case.has_body:
                headers["content-type"] = op.request_media_type
            # Per-request Cookie headers avoid shared client cookie state between concurrent cases.
            if cookies:
                cookie_request = httpx.Request("GET", base_url, cookies=cookies)
                headers["cookie"] = cookie_request.headers["cookie"]
            attempts = 0
            async with semaphore:
                start = time.perf_counter()
                retry_limit = config.retries if op.method in {"GET", "HEAD", "OPTIONS"} else 0
                while True:
                    attempts += 1
                    try:
                        request = httpx.Request(
                            op.method,
                            base_url.rstrip("/") + path,
                            headers=headers,
                            params=query,
                            content=json.dumps(case.body, allow_nan=False).encode()
                            if case.has_body
                            else None,
                        )
                        # httpx timeouts are per phase; wait_for bounds the whole exchange.
                        response = await asyncio.wait_for(
                            client.send(request), timeout=config.timeout_seconds
                        )
                        break
                    except (httpx.HTTPError, httpx.InvalidURL, TimeoutError, ValueError) as exc:
                        if attempts <= retry_limit and isinstance(
                            exc, (httpx.TransportError, TimeoutError)
                        ):
                            continue
                        return Result(
                            case_id=case.id,
                            verdict="failed",
                            errors=[f"request failed ({type(exc).__name__})"],
                            attempts=attempts,
                            latency_ms=(time.perf_counter() - start) * 1000,
                        )
                latency = (time.perf_counter() - start) * 1000
            errors = validate_response(response, case, op)
            for req_id in case.requirement_ids:
                budget = requirements[req_id].latency_ms
                if budget is not None and latency > budget:
                    errors.append(f"{req_id}: latency exceeds {budget:g} ms")
            return Result(
                case_id=case.id,
                verdict="failed" if errors else "passed",
                actual_status=response.status_code,
                latency_ms=latency,
                errors=errors,
                attempts=attempts,
            )

        results = await asyncio.gather(*(run_case(case) for case in plan.cases))
    return Run(plan_digest=plan_digest(plan), results=list(results))
