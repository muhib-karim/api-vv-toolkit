//! High-performance Rust accelerator for `api-vv-toolkit`.
//!
//! Provides:
//! - Memoized OpenAPI `$ref` local JSON-Pointer resolver with cycle detection & 3.0/3.1 semantics
//! - High-speed JSON-Schema Draft 2020-12 contract validator (single & Rayon-parallel batch)
//! - O(1) inverted-index requirements-to-endpoint traceability matrix builder & gap analyzer
//! - Structural JSON response-body differ (single & Rayon-parallel batch)

use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

const REF_ANNOTATIONS: [&str; 11] = [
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
];

// ---------------------------------------------------------------------------
// 1. Memoized OpenAPI $ref pointer resolver & cycle detector
// ---------------------------------------------------------------------------

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_ref_annotation(key: &str) -> bool {
    key.starts_with("x-") || REF_ANNOTATIONS.contains(&key)
}

fn lookup_pointer<'a>(root: &'a Value, pointer: &str) -> Result<&'a Value, String> {
    let decoded = percent_decode(&pointer[2..]);
    let mut target = root;
    for raw_part in decoded.split('/') {
        let part = raw_part.replace("~1", "/").replace("~0", "~");
        match target {
            Value::Array(arr) => {
                let idx: usize = part
                    .parse()
                    .map_err(|_| format!("unresolved local $ref: {pointer}"))?;
                target = arr
                    .get(idx)
                    .ok_or_else(|| format!("unresolved local $ref: {pointer}"))?;
            }
            Value::Object(map) => {
                target = map
                    .get(&part)
                    .ok_or_else(|| format!("unresolved local $ref: {pointer}"))?;
            }
            _ => return Err(format!("unresolved local $ref: {pointer}")),
        }
    }
    Ok(target)
}

fn visit_resolve(
    root: &Value,
    value: &Value,
    is_oa31: bool,
    stack: &mut Vec<String>,
    memo: &mut HashMap<String, Value>,
) -> Result<Value, String> {
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(visit_resolve(root, item, is_oa31, stack, memo)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            let Some(ref_val) = map.get("$ref") else {
                let mut out = Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(k.clone(), visit_resolve(root, v, is_oa31, stack, memo)?);
                }
                return Ok(Value::Object(out));
            };
            let ref_str = match ref_val.as_str() {
                Some(s) if s.starts_with("#/") => s,
                _ => {
                    return Err(format!(
                        "only local document $refs are supported: {ref_val}"
                    ));
                }
            };
            if stack.iter().any(|s| s == ref_str) {
                return Err(format!("recursive $ref is unsupported: {ref_str}"));
            }
            let resolved = if let Some(cached) = memo.get(ref_str) {
                cached.clone()
            } else {
                let target = lookup_pointer(root, ref_str)?;
                stack.push(ref_str.to_string());
                let res = visit_resolve(root, target, is_oa31, stack, memo);
                stack.pop();
                let resolved_val = res?;
                memo.insert(ref_str.to_string(), resolved_val.clone());
                resolved_val
            };

            if map.len() > 1 {
                let mut siblings = Map::with_capacity(map.len() - 1);
                for (k, v) in map {
                    if k != "$ref" {
                        siblings.insert(k.clone(), visit_resolve(root, v, is_oa31, stack, memo)?);
                    }
                }
                let Value::Object(resolved_map) = resolved else {
                    return Err("$ref siblings require an object target".to_string());
                };
                if is_oa31 {
                    if siblings.keys().all(|k| is_ref_annotation(k)) {
                        let mut merged = resolved_map;
                        for (k, v) in siblings {
                            merged.insert(k, v);
                        }
                        return Ok(Value::Object(merged));
                    }
                    let mut wrapper = Map::with_capacity(1);
                    wrapper.insert(
                        "allOf".to_string(),
                        Value::Array(vec![Value::Object(resolved_map), Value::Object(siblings)]),
                    );
                    return Ok(Value::Object(wrapper));
                }
                return Ok(Value::Object(resolved_map));
            }
            Ok(resolved)
        }
        _ => Ok(value.clone()),
    }
}

pub fn resolve_refs_json_core(doc_json: &str) -> Result<String, String> {
    let root: Value = serde_json::from_str(doc_json).map_err(|e| format!("invalid JSON: {e}"))?;
    let is_oa31 = root
        .as_object()
        .and_then(|o| o.get("openapi"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("3.1"));
    let mut stack = Vec::new();
    let mut memo = HashMap::new();
    let resolved = visit_resolve(&root, &root, is_oa31, &mut stack, &mut memo)?;
    serde_json::to_string(&resolved).map_err(|e| format!("serialize error: {e}"))
}

fn contains_forbidden_ref(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if map.contains_key("$ref")
                || map.contains_key("$dynamicRef")
                || map.contains_key("$recursiveRef")
                || map.contains_key("$id")
            {
                return true;
            }
            map.values().any(contains_forbidden_ref)
        }
        Value::Array(arr) => arr.iter().any(contains_forbidden_ref),
        _ => false,
    }
}

pub fn has_unresolved_refs_json_core(doc_json: &str) -> Result<bool, String> {
    let root: Value = serde_json::from_str(doc_json).map_err(|e| format!("invalid JSON: {e}"))?;
    Ok(contains_forbidden_ref(&root))
}

// ---------------------------------------------------------------------------
// 2. High-speed JSON-Schema Draft 2020-12 contract validator
// ---------------------------------------------------------------------------

const UNSUPPORTED_SCHEMA_KEYS: [&str; 17] = [
    "$ref",
    "$dynamicRef",
    "$recursiveRef",
    "$defs",
    "$id",
    "$anchor",
    "$dynamicAnchor",
    "format",
    "if",
    "then",
    "else",
    "dependentRequired",
    "dependentSchemas",
    "contains",
    "propertyNames",
    "unevaluatedProperties",
    "unevaluatedItems",
];

#[derive(Debug)]
pub enum ValidateOutcome {
    Errors(Vec<String>),
    Unsupported,
}

fn schema_supported(schema: &Value, regex_cache: &mut HashMap<String, Regex>) -> bool {
    match schema {
        Value::Bool(_) => true,
        Value::Object(map) => {
            for bad in UNSUPPORTED_SCHEMA_KEYS {
                if map.contains_key(bad) {
                    return false;
                }
            }
            if let Some(m) = map.get("multipleOf") {
                // Delegate non-integer float multipleOf to Python jsonschema for exact float semantics
                let is_int = m.as_i64().is_some()
                    || m.as_u64().is_some()
                    || m.as_f64()
                        .is_some_and(|f| f.is_finite() && f > 0.0 && f.fract() == 0.0);
                if !is_int {
                    return false;
                }
            }
            if let Some(pat) = map.get("pattern").and_then(Value::as_str) {
                if !regex_cache.contains_key(pat) {
                    match Regex::new(pat) {
                        Ok(re) => {
                            regex_cache.insert(pat.to_string(), re);
                        }
                        Err(_) => return false,
                    }
                }
            }
            if let Some(Value::Object(pp)) = map.get("patternProperties") {
                for (pat, sub) in pp {
                    if !regex_cache.contains_key(pat) {
                        match Regex::new(pat) {
                            Ok(re) => {
                                regex_cache.insert(pat.clone(), re);
                            }
                            Err(_) => return false,
                        }
                    }
                    if !schema_supported(sub, regex_cache) {
                        return false;
                    }
                }
            }
            if let Some(Value::Object(props)) = map.get("properties") {
                for sub in props.values() {
                    if !schema_supported(sub, regex_cache) {
                        return false;
                    }
                }
            }
            for key in ["items", "additionalProperties", "not"] {
                if let Some(sub) = map.get(key) {
                    if !schema_supported(sub, regex_cache) {
                        return false;
                    }
                }
            }
            for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    for sub in arr {
                        if !schema_supported(sub, regex_cache) {
                            return false;
                        }
                    }
                }
            }
            true
        }
        _ => false,
    }
}

fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(ix), Some(iy)) => ix == iy,
            _ => match (x.as_f64(), y.as_f64()) {
                (Some(fx), Some(fy)) => fx == fy,
                _ => false,
            },
        },
        (Value::Array(xa), Value::Array(ya)) => {
            xa.len() == ya.len() && xa.iter().zip(ya.iter()).all(|(u, v)| json_equal(u, v))
        }
        (Value::Object(xo), Value::Object(yo)) => {
            xo.len() == yo.len()
                && xo
                    .iter()
                    .all(|(k, v)| yo.get(k).is_some_and(|yv| json_equal(v, yv)))
        }
        _ => false,
    }
}

fn matches_type(val: &Value, kind: &str) -> bool {
    match kind {
        "null" => val.is_null(),
        "boolean" => val.is_boolean(),
        "string" => val.is_string(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        "number" => val.is_number(),
        "integer" => match val {
            Value::Number(n) => {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        _ => false,
    }
}

fn format_error(label: &str, path: &[String], validator: &str) -> String {
    format!("{label} schema: /{} [{validator}]", path.join("/"))
}

fn validate_node(
    val: &Value,
    schema: &Value,
    label: &str,
    path: &mut Vec<String>,
    regex_cache: &HashMap<String, Regex>,
    out: &mut Vec<String>,
    stop_on_first: bool,
) {
    match schema {
        Value::Bool(true) => {}
        Value::Bool(false) => {
            out.push(format_error(label, path, "false"));
        }
        Value::Object(map) => {
            for (kw, kw_val) in map {
                let prev_len = out.len();
                match kw.as_str() {
                    "type" => {
                        let ok = match kw_val {
                            Value::String(s) => matches_type(val, s),
                            Value::Array(arr) => arr
                                .iter()
                                .filter_map(Value::as_str)
                                .any(|s| matches_type(val, s)),
                            _ => true,
                        };
                        if !ok {
                            out.push(format_error(label, path, "type"));
                        }
                    }
                    "const" => {
                        if !json_equal(val, kw_val) {
                            out.push(format_error(label, path, "const"));
                        }
                    }
                    "enum" => {
                        if let Value::Array(en) = kw_val {
                            if !en.iter().any(|item| json_equal(val, item)) {
                                out.push(format_error(label, path, "enum"));
                            }
                        }
                    }
                    "minimum" => {
                        if let (Value::Number(n), Some(min)) = (val, kw_val.as_f64()) {
                            if n.as_f64().is_some_and(|v| v < min) {
                                out.push(format_error(label, path, "minimum"));
                            }
                        }
                    }
                    "maximum" => {
                        if let (Value::Number(n), Some(max)) = (val, kw_val.as_f64()) {
                            if n.as_f64().is_some_and(|v| v > max) {
                                out.push(format_error(label, path, "maximum"));
                            }
                        }
                    }
                    "exclusiveMinimum" => {
                        if let (Value::Number(n), Some(emin)) = (val, kw_val.as_f64()) {
                            if n.as_f64().is_some_and(|v| v <= emin) {
                                out.push(format_error(label, path, "exclusiveMinimum"));
                            }
                        }
                    }
                    "exclusiveMaximum" => {
                        if let (Value::Number(n), Some(emax)) = (val, kw_val.as_f64()) {
                            if n.as_f64().is_some_and(|v| v >= emax) {
                                out.push(format_error(label, path, "exclusiveMaximum"));
                            }
                        }
                    }
                    "multipleOf" => {
                        if let (Value::Number(n), Some(m)) = (val, kw_val.as_f64()) {
                            if m > 0.0 {
                                if let Some(v) = n.as_f64() {
                                    let ok = match (n.as_i64(), kw_val.as_i64()) {
                                        (Some(iv), Some(im)) if im > 0 => iv % im == 0,
                                        _ => {
                                            let q = v / m;
                                            q.is_finite() && q.fract() == 0.0
                                        }
                                    };
                                    if !ok {
                                        out.push(format_error(label, path, "multipleOf"));
                                    }
                                }
                            }
                        }
                    }
                    "minLength" => {
                        if let (Value::String(s), Some(min_l)) = (val, kw_val.as_u64()) {
                            if (s.chars().count() as u64) < min_l {
                                out.push(format_error(label, path, "minLength"));
                            }
                        }
                    }
                    "maxLength" => {
                        if let (Value::String(s), Some(max_l)) = (val, kw_val.as_u64()) {
                            if (s.chars().count() as u64) > max_l {
                                out.push(format_error(label, path, "maxLength"));
                            }
                        }
                    }
                    "pattern" => {
                        if let (Value::String(s), Some(pat)) = (val, kw_val.as_str()) {
                            if let Some(re) = regex_cache.get(pat) {
                                if !re.is_match(s) {
                                    out.push(format_error(label, path, "pattern"));
                                }
                            }
                        }
                    }
                    "minItems" => {
                        if let (Value::Array(arr), Some(min_i)) = (val, kw_val.as_u64()) {
                            if (arr.len() as u64) < min_i {
                                out.push(format_error(label, path, "minItems"));
                            }
                        }
                    }
                    "maxItems" => {
                        if let (Value::Array(arr), Some(max_i)) = (val, kw_val.as_u64()) {
                            if (arr.len() as u64) > max_i {
                                out.push(format_error(label, path, "maxItems"));
                            }
                        }
                    }
                    "uniqueItems" => {
                        if let Value::Array(arr) = val {
                            if kw_val.as_bool() == Some(true) {
                                let mut dup = false;
                                'uniq: for i in 0..arr.len() {
                                    for j in (i + 1)..arr.len() {
                                        if json_equal(&arr[i], &arr[j]) {
                                            dup = true;
                                            break 'uniq;
                                        }
                                    }
                                }
                                if dup {
                                    out.push(format_error(label, path, "uniqueItems"));
                                }
                            }
                        }
                    }
                    "prefixItems" => {
                        if let (Value::Array(arr), Value::Array(prefix_items)) = (val, kw_val) {
                            for (idx, (item, sub)) in arr.iter().zip(prefix_items.iter()).enumerate() {
                                path.push(idx.to_string());
                                validate_node(item, sub, label, path, regex_cache, out, stop_on_first);
                                path.pop();
                                if stop_on_first && !out.is_empty() {
                                    return;
                                }
                            }
                        }
                    }
                    "items" => {
                        if let Value::Array(arr) = val {
                            let prefix_len = map
                                .get("prefixItems")
                                .and_then(Value::as_array)
                                .map_or(0, Vec::len);
                            for (idx, item) in arr.iter().enumerate().skip(prefix_len) {
                                path.push(idx.to_string());
                                validate_node(item, kw_val, label, path, regex_cache, out, stop_on_first);
                                path.pop();
                                if stop_on_first && !out.is_empty() {
                                    return;
                                }
                            }
                        }
                    }
                    "minProperties" => {
                        if let (Value::Object(obj), Some(min_p)) = (val, kw_val.as_u64()) {
                            if (obj.len() as u64) < min_p {
                                out.push(format_error(label, path, "minProperties"));
                            }
                        }
                    }
                    "maxProperties" => {
                        if let (Value::Object(obj), Some(max_p)) = (val, kw_val.as_u64()) {
                            if (obj.len() as u64) > max_p {
                                out.push(format_error(label, path, "maxProperties"));
                            }
                        }
                    }
                    "required" => {
                        if let (Value::Object(obj), Value::Array(req)) = (val, kw_val) {
                            for key in req.iter().filter_map(Value::as_str) {
                                if !obj.contains_key(key) {
                                    out.push(format_error(label, path, "required"));
                                    if stop_on_first {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    "properties" => {
                        if let (Value::Object(obj), Value::Object(pm)) = (val, kw_val) {
                            for (k, sub) in pm {
                                if let Some(v) = obj.get(k) {
                                    path.push(k.clone());
                                    validate_node(v, sub, label, path, regex_cache, out, stop_on_first);
                                    path.pop();
                                    if stop_on_first && !out.is_empty() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    "patternProperties" => {
                        if let (Value::Object(obj), Value::Object(ppm)) = (val, kw_val) {
                            for (pat, sub) in ppm {
                                if let Some(re) = regex_cache.get(pat) {
                                    for (k, v) in obj {
                                        if re.is_match(k) {
                                            path.push(k.clone());
                                            validate_node(
                                                v,
                                                sub,
                                                label,
                                                path,
                                                regex_cache,
                                                out,
                                                stop_on_first,
                                            );
                                            path.pop();
                                            if stop_on_first && !out.is_empty() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "additionalProperties" => {
                        if let Value::Object(obj) = val {
                            let props = map.get("properties").and_then(Value::as_object);
                            let pat_props = map.get("patternProperties").and_then(Value::as_object);
                            let mut has_extra = false;
                            for (k, v) in obj {
                                let in_props = props.is_some_and(|pm| pm.contains_key(k));
                                let in_pats = !in_props
                                    && pat_props.is_some_and(|ppm| {
                                        ppm.keys()
                                            .any(|pat| regex_cache.get(pat).is_some_and(|re| re.is_match(k)))
                                    });
                                if !in_props && !in_pats {
                                    match kw_val {
                                        Value::Bool(true) => {}
                                        Value::Bool(false) => {
                                            has_extra = true;
                                            break;
                                        }
                                        sub => {
                                            path.push(k.clone());
                                            validate_node(
                                                v,
                                                sub,
                                                label,
                                                path,
                                                regex_cache,
                                                out,
                                                stop_on_first,
                                            );
                                            path.pop();
                                            if stop_on_first && !out.is_empty() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                            if has_extra {
                                out.push(format_error(label, path, "additionalProperties"));
                            }
                        }
                    }
                    "allOf" => {
                        if let Value::Array(subs) = kw_val {
                            for sub in subs {
                                validate_node(val, sub, label, path, regex_cache, out, stop_on_first);
                                if stop_on_first && !out.is_empty() {
                                    return;
                                }
                            }
                        }
                    }
                    "anyOf" => {
                        if let Value::Array(subs) = kw_val {
                            let any_ok = subs.iter().any(|sub| {
                                let mut tmp = Vec::new();
                                validate_node(val, sub, label, path, regex_cache, &mut tmp, true);
                                tmp.is_empty()
                            });
                            if !any_ok {
                                out.push(format_error(label, path, "anyOf"));
                            }
                        }
                    }
                    "oneOf" => {
                        if let Value::Array(subs) = kw_val {
                            let matched = subs
                                .iter()
                                .filter(|sub| {
                                    let mut tmp = Vec::new();
                                    validate_node(val, sub, label, path, regex_cache, &mut tmp, true);
                                    tmp.is_empty()
                                })
                                .count();
                            if matched != 1 {
                                out.push(format_error(label, path, "oneOf"));
                            }
                        }
                    }
                    "not" => {
                        let mut tmp = Vec::new();
                        validate_node(val, kw_val, label, path, regex_cache, &mut tmp, true);
                        if tmp.is_empty() {
                            out.push(format_error(label, path, "not"));
                        }
                    }
                    _ => {}
                }
                if stop_on_first && out.len() > prev_len {
                    return;
                }
            }
        }
        _ => {}
    }
}

pub fn validate_schema_json_core(
    value_json: &str,
    schema_json: &str,
    label: &str,
    stop_on_first: bool,
) -> Result<ValidateOutcome, String> {
    let schema: Value =
        serde_json::from_str(schema_json).map_err(|e| format!("invalid schema JSON: {e}"))?;
    let mut regex_cache = HashMap::new();
    if !schema_supported(&schema, &mut regex_cache) {
        return Ok(ValidateOutcome::Unsupported);
    }
    let val: Value =
        serde_json::from_str(value_json).map_err(|e| format!("invalid value JSON: {e}"))?;
    let mut path = Vec::new();
    let mut errors = Vec::new();
    validate_node(
        &val,
        &schema,
        label,
        &mut path,
        &regex_cache,
        &mut errors,
        stop_on_first,
    );
    Ok(ValidateOutcome::Errors(errors))
}

pub fn validate_schema_batch_json_core(
    values_json: &[String],
    schema_json: &str,
    label: &str,
) -> Result<Option<Vec<Vec<String>>>, String> {
    let schema: Value =
        serde_json::from_str(schema_json).map_err(|e| format!("invalid schema JSON: {e}"))?;
    let mut regex_cache = HashMap::new();
    if !schema_supported(&schema, &mut regex_cache) {
        return Ok(None);
    }
    let res: Result<Vec<Vec<String>>, String> = values_json
        .par_iter()
        .map(|vj| {
            let val: Value =
                serde_json::from_str(vj).map_err(|e| format!("invalid value JSON: {e}"))?;
            let mut path = Vec::new();
            let mut errors = Vec::new();
            validate_node(&val, &schema, label, &mut path, &regex_cache, &mut errors, false);
            Ok(errors)
        })
        .collect();
    Ok(Some(res?))
}

// ---------------------------------------------------------------------------
// 3. O(1) Requirements-to-Endpoint Traceability Matrix & Gap Analyzer
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CoverInput {
    pub operation_id: String,
    pub responses: Vec<String>,
    pub checks: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReqInput {
    pub id: String,
    pub verification_method: String,
    pub covers: Vec<CoverInput>,
}

#[derive(Debug, Deserialize)]
pub struct CaseInput {
    pub id: String,
    pub operation_id: String,
    pub expected_status: String,
    pub enabled: bool,
    pub checks: Vec<String>,
    pub requirement_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct MatrixPayload {
    pub operations: Vec<String>,
    pub requirements: Vec<ReqInput>,
    pub cases: Vec<CaseInput>,
    pub verdicts: HashMap<String, String>,
}

#[derive(Debug, Serialize)]
pub struct MatrixRowOutput {
    pub requirement_id: String,
    pub status: String,
    pub case_ids: Vec<String>,
    pub verdicts: Vec<(String, String)>,
}

#[derive(Debug, Serialize)]
pub struct MatrixOutput {
    pub rows: Vec<MatrixRowOutput>,
    pub untraced_tests: Vec<String>,
    pub operations_without_requirements: Vec<String>,
}

pub fn build_traceability_matrix_core(payload_json: &str) -> Result<String, String> {
    let payload: MatrixPayload =
        serde_json::from_str(payload_json).map_err(|e| format!("invalid matrix payload: {e}"))?;

    // O(C) inverted index: requirement_id -> Vec<case index in plan order>
    let mut req_to_cases: HashMap<&str, Vec<usize>> = HashMap::with_capacity(payload.requirements.len());
    let mut untraced_tests: Vec<String> = Vec::new();

    for (idx, case) in payload.cases.iter().enumerate() {
        if case.requirement_ids.is_empty() {
            untraced_tests.push(case.id.clone());
        } else {
            for rid in &case.requirement_ids {
                req_to_cases.entry(rid.as_str()).or_default().push(idx);
            }
        }
    }

    let mut mapped_ops: HashSet<&str> = HashSet::new();
    let mut rows: Vec<MatrixRowOutput> = Vec::with_capacity(payload.requirements.len());

    for req in &payload.requirements {
        for cover in &req.covers {
            mapped_ops.insert(cover.operation_id.as_str());
        }
        let case_indices = req_to_cases
            .get(req.id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut case_ids = Vec::with_capacity(case_indices.len());
        let mut verdicts_out = Vec::with_capacity(case_indices.len());
        let mut any_failed = false;
        let mut any_passed = false;
        let mut all_enabled_passed = true;

        // O(1) lookup sets built ONLY over passed cases for this requirement
        let mut passed_op_resp: HashSet<(&str, &str)> = HashSet::new();
        let mut passed_op_resp_check: HashSet<(&str, &str, &str)> = HashSet::new();

        for &cidx in case_indices {
            let c = &payload.cases[cidx];
            let verdict = payload
                .verdicts
                .get(&c.id)
                .map(String::as_str)
                .unwrap_or("not run");
            case_ids.push(c.id.clone());
            verdicts_out.push((c.id.clone(), verdict.to_string()));
            if verdict == "failed" {
                any_failed = true;
            }
            if verdict == "passed" {
                any_passed = true;
                passed_op_resp.insert((c.operation_id.as_str(), c.expected_status.as_str()));
                for chk in &c.checks {
                    passed_op_resp_check.insert((
                        c.operation_id.as_str(),
                        c.expected_status.as_str(),
                        chk.as_str(),
                    ));
                }
            } else if c.enabled {
                all_enabled_passed = false;
            }
        }

        let status = if any_failed {
            "failed"
        } else if !any_passed {
            "not covered"
        } else {
            let covered = req.covers.iter().all(|cover| {
                cover.responses.iter().all(|resp| {
                    if cover.checks.is_empty() {
                        passed_op_resp.contains(&(cover.operation_id.as_str(), resp.as_str()))
                    } else {
                        cover.checks.iter().all(|chk| {
                            passed_op_resp_check.contains(&(
                                cover.operation_id.as_str(),
                                resp.as_str(),
                                chk.as_str(),
                            ))
                        })
                    }
                })
            });
            if covered && all_enabled_passed {
                "verified"
            } else {
                "partially covered"
            }
        };

        rows.push(MatrixRowOutput {
            requirement_id: req.id.clone(),
            status: status.to_string(),
            case_ids,
            verdicts: verdicts_out,
        });
    }

    let mut operations_without_requirements: Vec<String> = payload
        .operations
        .iter()
        .filter(|op| !mapped_ops.contains(op.as_str()))
        .cloned()
        .collect();
    operations_without_requirements.sort();

    let output = MatrixOutput {
        rows,
        untraced_tests,
        operations_without_requirements,
    };
    serde_json::to_string(&output).map_err(|e| format!("serialize error: {e}"))
}

#[derive(Debug, Deserialize)]
pub struct TraceBatchPayload {
    pub requirements: Vec<ReqInput>,
    pub cases: Vec<CaseInput>,
}

/// O(R + C) inverted-index requirement tracer for all cases in a plan.
pub fn trace_cases_batch_core(payload_json: &str) -> Result<Vec<Vec<String>>, String> {
    let payload: TraceBatchPayload =
        serde_json::from_str(payload_json).map_err(|e| format!("invalid trace payload: {e}"))?;

    // Map (operation_id, response) -> list of (req_id, Option<&HashSet<check>>)
    let mut wildcard_index: HashMap<(&str, &str), Vec<&str>> = HashMap::new();
    let mut check_index: HashMap<(&str, &str, &str), Vec<&str>> = HashMap::new();

    for req in &payload.requirements {
        if req.verification_method != "test" && req.verification_method != "demonstration" {
            continue;
        }
        for cover in &req.covers {
            for resp in &cover.responses {
                if cover.checks.is_empty() {
                    wildcard_index
                        .entry((cover.operation_id.as_str(), resp.as_str()))
                        .or_default()
                        .push(req.id.as_str());
                } else {
                    for chk in &cover.checks {
                        check_index
                            .entry((cover.operation_id.as_str(), resp.as_str(), chk.as_str()))
                            .or_default()
                            .push(req.id.as_str());
                    }
                }
            }
        }
    }

    let mut result = Vec::with_capacity(payload.cases.len());
    for case in &payload.cases {
        let mut matched: HashSet<&str> = HashSet::new();
        if let Some(rids) = wildcard_index.get(&(case.operation_id.as_str(), case.expected_status.as_str())) {
            matched.extend(rids.iter().copied());
        }
        for chk in &case.checks {
            if let Some(rids) = check_index.get(&(
                case.operation_id.as_str(),
                case.expected_status.as_str(),
                chk.as_str(),
            )) {
                matched.extend(rids.iter().copied());
            }
        }
        let mut sorted: Vec<String> = matched.into_iter().map(str::to_string).collect();
        sorted.sort();
        result.push(sorted);
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// 4. Fast Structural JSON Response-Body Diffing
// ---------------------------------------------------------------------------

pub type BodyDiffEntry = (String, String, Option<String>, Option<String>);

fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn compact_repr(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn diff_values(old: &Value, new: &Value, path: &str, out: &mut Vec<BodyDiffEntry>) {
    if json_equal(old, new) {
        return;
    }
    let (ok, nk) = (value_kind(old), value_kind(new));
    if ok != nk {
        out.push((
            path.to_string(),
            "type_changed".to_string(),
            Some(compact_repr(old)),
            Some(compact_repr(new)),
        ));
        return;
    }
    match (old, new) {
        (Value::Object(om), Value::Object(nm)) => {
            let mut keys: Vec<&str> = om.keys().chain(nm.keys()).map(String::as_str).collect();
            keys.sort_unstable();
            keys.dedup();
            for k in keys {
                let child_path = if path.is_empty() {
                    format!("/{k}")
                } else {
                    format!("{path}/{k}")
                };
                match (om.get(k), nm.get(k)) {
                    (Some(ov), None) => out.push((
                        child_path,
                        "removed".to_string(),
                        Some(compact_repr(ov)),
                        None,
                    )),
                    (None, Some(nv)) => out.push((
                        child_path,
                        "added".to_string(),
                        None,
                        Some(compact_repr(nv)),
                    )),
                    (Some(ov), Some(nv)) => diff_values(ov, nv, &child_path, out),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(oa), Value::Array(na)) => {
            let max_len = oa.len().max(na.len());
            for i in 0..max_len {
                let child_path = if path.is_empty() {
                    format!("/{i}")
                } else {
                    format!("{path}/{i}")
                };
                match (oa.get(i), na.get(i)) {
                    (Some(ov), None) => out.push((
                        child_path,
                        "removed".to_string(),
                        Some(compact_repr(ov)),
                        None,
                    )),
                    (None, Some(nv)) => out.push((
                        child_path,
                        "added".to_string(),
                        None,
                        Some(compact_repr(nv)),
                    )),
                    (Some(ov), Some(nv)) => diff_values(ov, nv, &child_path, out),
                    (None, None) => {}
                }
            }
        }
        _ => out.push((
            path.to_string(),
            "changed".to_string(),
            Some(compact_repr(old)),
            Some(compact_repr(new)),
        )),
    }
}

pub fn diff_json_bodies_core(old_json: &str, new_json: &str) -> Result<Vec<BodyDiffEntry>, String> {
    let old_val: Value =
        serde_json::from_str(old_json).map_err(|e| format!("invalid old JSON: {e}"))?;
    let new_val: Value =
        serde_json::from_str(new_json).map_err(|e| format!("invalid new JSON: {e}"))?;
    let mut out = Vec::new();
    diff_values(&old_val, &new_val, "", &mut out);
    Ok(out)
}

pub fn diff_json_bodies_batch_core(
    pairs: &[(String, String)],
) -> Result<Vec<Vec<BodyDiffEntry>>, String> {
    pairs
        .par_iter()
        .map(|(old_j, new_j)| diff_json_bodies_core(old_j, new_j))
        .collect()
}

// ---------------------------------------------------------------------------
// PyO3 bindings
// ---------------------------------------------------------------------------

#[cfg(feature = "python")]
mod py_bindings {
    use super::*;
    use pyo3::exceptions::{PyTypeError, PyValueError};
    use pyo3::prelude::*;
    use pyo3::types::{PyAny, PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
    use std::collections::{BTreeSet, HashMap, HashSet};

    type ReqCoverTuple = (String, Vec<String>, Vec<String>);
    type ReqNativeTuple = (String, String, Vec<ReqCoverTuple>);
    type CaseTraceTuple = (String, String, Vec<String>);
    type CaseMatrixTuple = (String, String, String, bool, Vec<String>, Vec<String>);
    type MatrixRowTuple = (String, String, Vec<String>, Vec<(String, String)>);
    type MatrixNativeOutput = (Vec<MatrixRowTuple>, Vec<String>, Vec<String>);

    fn py_to_value(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
        if obj.is_none() {
            return Ok(Value::Null);
        }
        if obj.is_instance_of::<PyBool>() {
            return Ok(Value::Bool(obj.extract::<bool>()?));
        }
        if obj.is_instance_of::<PyInt>() {
            if let Ok(i) = obj.extract::<i64>() {
                return Ok(Value::Number(i.into()));
            }
            if let Ok(u) = obj.extract::<u64>() {
                return Ok(Value::Number(u.into()));
            }
            let f = obj.extract::<f64>()?;
            if !f.is_finite() {
                return Err(PyValueError::new_err("Out of range float values are not JSON compliant"));
            }
            return serde_json::Number::from_f64(f)
                .map(Value::Number)
                .ok_or_else(|| PyValueError::new_err("non-finite number"));
        }
        if obj.is_instance_of::<PyFloat>() {
            let f = obj.extract::<f64>()?;
            if !f.is_finite() {
                return Err(PyValueError::new_err("Out of range float values are not JSON compliant"));
            }
            return serde_json::Number::from_f64(f)
                .map(Value::Number)
                .ok_or_else(|| PyValueError::new_err("non-finite float"));
        }
        if let Ok(s) = obj.downcast::<PyString>() {
            return Ok(Value::String(s.to_str()?.to_owned()));
        }
        if let Ok(list) = obj.downcast::<PyList>() {
            let mut out = Vec::with_capacity(list.len());
            for item in list.iter() {
                out.push(py_to_value(&item)?);
            }
            return Ok(Value::Array(out));
        }
        if let Ok(tup) = obj.downcast::<PyTuple>() {
            let mut out = Vec::with_capacity(tup.len());
            for item in tup.iter() {
                out.push(py_to_value(&item)?);
            }
            return Ok(Value::Array(out));
        }
        if let Ok(dict) = obj.downcast::<PyDict>() {
            let mut map = serde_json::Map::with_capacity(dict.len());
            for (k, v) in dict.iter() {
                let ks = k
                    .downcast::<PyString>()
                    .map_err(|_| PyTypeError::new_err("JSON object keys must be strings"))?;
                map.insert(ks.to_str()?.to_owned(), py_to_value(&v)?);
            }
            return Ok(Value::Object(map));
        }
        Err(PyTypeError::new_err("Object is not JSON serializable"))
    }

    fn value_to_py(py: Python<'_>, val: &Value) -> PyResult<Py<PyAny>> {
        match val {
            Value::Null => Ok(py.None()),
            Value::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any().unbind()),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(i.into_pyobject(py)?.into_any().unbind())
                } else if let Some(u) = n.as_u64() {
                    Ok(u.into_pyobject(py)?.into_any().unbind())
                } else {
                    Ok(n.as_f64().unwrap_or(0.0).into_pyobject(py)?.into_any().unbind())
                }
            }
            Value::String(s) => Ok(PyString::new(py, s).into_any().unbind()),
            Value::Array(arr) => {
                let mut items = Vec::with_capacity(arr.len());
                for item in arr {
                    items.push(value_to_py(py, item)?);
                }
                Ok(PyList::new(py, items)?.into_any().unbind())
            }
            Value::Object(map) => {
                let dict = PyDict::new(py);
                for (k, v) in map {
                    dict.set_item(k, value_to_py(py, v)?)?;
                }
                Ok(dict.into_any().unbind())
            }
        }
    }

    fn py_kind(obj: &Bound<'_, PyAny>) -> PyResult<&'static str> {
        if obj.is_none() {
            Ok("null")
        } else if obj.is_instance_of::<PyBool>() {
            Ok("boolean")
        } else if obj.is_instance_of::<PyInt>() || obj.is_instance_of::<PyFloat>() {
            Ok("number")
        } else if obj.is_instance_of::<PyString>() {
            Ok("string")
        } else if obj.is_instance_of::<PyList>() || obj.is_instance_of::<PyTuple>() {
            Ok("array")
        } else if obj.is_instance_of::<PyDict>() {
            Ok("object")
        } else {
            Err(PyTypeError::new_err("Object is not JSON serializable"))
        }
    }

    fn py_compact(obj: &Bound<'_, PyAny>) -> PyResult<String> {
        let val = py_to_value(obj)?;
        serde_json::to_string(&val).map_err(|e| PyValueError::new_err(e.to_string()))
    }

    fn py_diff_values(
        old: &Bound<'_, PyAny>,
        new: &Bound<'_, PyAny>,
        path: &str,
        out: &mut Vec<BodyDiffEntry>,
    ) -> PyResult<()> {
        if old.is(new) {
            return Ok(());
        }
        let ok = py_kind(old)?;
        let nk = py_kind(new)?;
        if ok != nk {
            out.push((
                path.to_owned(),
                "type_changed".to_owned(),
                Some(py_compact(old)?),
                Some(py_compact(new)?),
            ));
            return Ok(());
        }
        match ok {
            "null" => Ok(()),
            "boolean" => {
                if old.extract::<bool>()? != new.extract::<bool>()? {
                    out.push((
                        path.to_owned(),
                        "changed".to_owned(),
                        Some(py_compact(old)?),
                        Some(py_compact(new)?),
                    ));
                }
                Ok(())
            }
            "number" => {
                let oa = old.extract::<f64>()?;
                let nb = new.extract::<f64>()?;
                if !oa.is_finite() || !nb.is_finite() {
                    return Err(PyValueError::new_err("non-finite float"));
                }
                let eq = match (old.extract::<i64>(), new.extract::<i64>()) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => oa == nb,
                };
                if !eq {
                    out.push((
                        path.to_owned(),
                        "changed".to_owned(),
                        Some(py_compact(old)?),
                        Some(py_compact(new)?),
                    ));
                }
                Ok(())
            }
            "string" => {
                let os = old.downcast::<PyString>()?.to_str()?;
                let ns = new.downcast::<PyString>()?.to_str()?;
                if os != ns {
                    out.push((
                        path.to_owned(),
                        "changed".to_owned(),
                        Some(
                            serde_json::to_string(os)
                                .map_err(|e| PyValueError::new_err(e.to_string()))?,
                        ),
                        Some(
                            serde_json::to_string(ns)
                                .map_err(|e| PyValueError::new_err(e.to_string()))?,
                        ),
                    ));
                }
                Ok(())
            }
            "array" => {
                let oa: Vec<Bound<'_, PyAny>> = old.try_iter()?.collect::<PyResult<_>>()?;
                let na: Vec<Bound<'_, PyAny>> = new.try_iter()?.collect::<PyResult<_>>()?;
                let max_len = oa.len().max(na.len());
                for i in 0..max_len {
                    let child = if path == "/" {
                        format!("/{i}")
                    } else {
                        format!("{path}/{i}")
                    };
                    match (oa.get(i), na.get(i)) {
                        (Some(ov), Some(nv)) => py_diff_values(ov, nv, &child, out)?,
                        (Some(ov), None) => out.push((
                            child,
                            "removed".to_owned(),
                            Some(py_compact(ov)?),
                            None,
                        )),
                        (None, Some(nv)) => out.push((
                            child,
                            "added".to_owned(),
                            None,
                            Some(py_compact(nv)?),
                        )),
                        (None, None) => {}
                    }
                }
                Ok(())
            }
            "object" => {
                let om = old.downcast::<PyDict>()?;
                let nm = new.downcast::<PyDict>()?;
                let mut keys: Vec<String> = Vec::with_capacity(om.len().max(nm.len()));
                let mut seen: HashSet<String> = HashSet::with_capacity(om.len().max(nm.len()));
                for k in om.keys().iter() {
                    let ks = k
                        .downcast::<PyString>()
                        .map_err(|_| PyTypeError::new_err("JSON object keys must be strings"))?
                        .to_str()?
                        .to_owned();
                    if seen.insert(ks.clone()) {
                        keys.push(ks);
                    }
                }
                for k in nm.keys().iter() {
                    let ks = k
                        .downcast::<PyString>()
                        .map_err(|_| PyTypeError::new_err("JSON object keys must be strings"))?
                        .to_str()?
                        .to_owned();
                    if seen.insert(ks.clone()) {
                        keys.push(ks);
                    }
                }
                keys.sort();
                for k in keys {
                    let escaped = k.replace('~', "~0").replace('/', "~1");
                    let child = if path == "/" {
                        format!("/{escaped}")
                    } else {
                        format!("{path}/{escaped}")
                    };
                    match (om.get_item(&k)?, nm.get_item(&k)?) {
                        (Some(ov), Some(nv)) => py_diff_values(&ov, &nv, &child, out)?,
                        (Some(ov), None) => out.push((
                            child,
                            "removed".to_owned(),
                            Some(py_compact(&ov)?),
                            None,
                        )),
                        (None, Some(nv)) => out.push((
                            child,
                            "added".to_owned(),
                            None,
                            Some(py_compact(&nv)?),
                        )),
                        (None, None) => {}
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    #[pyfunction]
    fn resolve_refs_json(doc_json: &str) -> PyResult<String> {
        resolve_refs_json_core(doc_json).map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn resolve_refs_py(py: Python<'_>, doc: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let val = py_to_value(doc)?;
        let is_oa31 = val
            .as_object()
            .and_then(|o| o.get("openapi"))
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("3.1"));
        let resolved = py
            .allow_threads(|| {
                let mut memo = HashMap::new();
                let mut stack = Vec::new();
                visit_resolve(&val, &val, is_oa31, &mut stack, &mut memo)
            })
            .map_err(PyValueError::new_err)?;
        value_to_py(py, &resolved)
    }

    #[pyfunction]
    fn has_unresolved_refs_json(doc_json: &str) -> PyResult<bool> {
        has_unresolved_refs_json_core(doc_json).map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn validate_schema_json(
        value_json: &str,
        schema_json: &str,
        label: &str,
        stop_on_first: bool,
    ) -> PyResult<Option<Vec<String>>> {
        match validate_schema_json_core(value_json, schema_json, label, stop_on_first)
            .map_err(PyValueError::new_err)?
        {
            ValidateOutcome::Unsupported => Ok(None),
            ValidateOutcome::Errors(errs) => Ok(Some(errs)),
        }
    }

    #[pyfunction]
    fn validate_schema_py(
        val_obj: &Bound<'_, PyAny>,
        schema_obj: &Bound<'_, PyAny>,
        label: &str,
        stop_on_first: bool,
    ) -> PyResult<Option<Vec<String>>> {
        let schema = py_to_value(schema_obj)?;
        let mut regex_cache = HashMap::new();
        if !schema_supported(&schema, &mut regex_cache) {
            return Ok(None);
        }
        let val = py_to_value(val_obj)?;
        let mut path = Vec::new();
        let mut errors = Vec::new();
        validate_node(
            &val,
            &schema,
            label,
            &mut path,
            &regex_cache,
            &mut errors,
            stop_on_first,
        );
        Ok(Some(errors))
    }

    #[pyfunction]
    fn validate_schema_batch_json(
        py: Python<'_>,
        values_json: Vec<String>,
        schema_json: &str,
        label: &str,
    ) -> PyResult<Option<Vec<Vec<String>>>> {
        let schema_owned = schema_json.to_owned();
        let label_owned = label.to_owned();
        py.allow_threads(move || {
            validate_schema_batch_json_core(&values_json, &schema_owned, &label_owned)
        })
        .map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn validate_schema_batch_py(
        py: Python<'_>,
        values: &Bound<'_, PyList>,
        schema_obj: &Bound<'_, PyAny>,
        label: &str,
    ) -> PyResult<Option<Vec<Vec<String>>>> {
        let schema = py_to_value(schema_obj)?;
        let mut regex_cache = HashMap::new();
        if !schema_supported(&schema, &mut regex_cache) {
            return Ok(None);
        }
        let mut vals = Vec::with_capacity(values.len());
        for item in values.iter() {
            vals.push(py_to_value(&item)?);
        }
        let label_owned = label.to_owned();
        let out = py.allow_threads(move || {
            vals.par_iter()
                .map(|val| {
                    let mut path = Vec::new();
                    let mut errors = Vec::new();
                    validate_node(
                        val,
                        &schema,
                        &label_owned,
                        &mut path,
                        &regex_cache,
                        &mut errors,
                        false,
                    );
                    errors
                })
                .collect()
        });
        Ok(Some(out))
    }

    #[pyfunction]
    fn build_traceability_matrix_json(payload_json: &str) -> PyResult<String> {
        build_traceability_matrix_core(payload_json).map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn build_traceability_matrix_native(
        py: Python<'_>,
        requirements: Vec<ReqNativeTuple>,
        cases: Vec<CaseMatrixTuple>,
        operations: Vec<String>,
        verdicts: HashMap<String, String>,
    ) -> PyResult<MatrixNativeOutput> {
        let out = py.allow_threads(move || {
            let mut req_to_cases: HashMap<&str, Vec<usize>> =
                HashMap::with_capacity(requirements.len());
            let mut untraced_tests: Vec<String> = Vec::new();
            for (idx, c) in cases.iter().enumerate() {
                if c.5.is_empty() {
                    untraced_tests.push(c.0.clone());
                } else {
                    for rid in &c.5 {
                        req_to_cases.entry(rid.as_str()).or_default().push(idx);
                    }
                }
            }

            let mut mapped_ops: HashSet<&str> = HashSet::with_capacity(operations.len());
            for req in &requirements {
                for cover in &req.2 {
                    mapped_ops.insert(cover.0.as_str());
                }
            }
            let mut operations_without_requirements: Vec<String> = operations
                .iter()
                .filter(|op| !mapped_ops.contains(op.as_str()))
                .cloned()
                .collect();
            operations_without_requirements.sort();
            operations_without_requirements.dedup();

            let rows: Vec<MatrixRowTuple> = requirements
                .par_iter()
                .map(|req| {
                    let case_indices = req_to_cases
                        .get(req.0.as_str())
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);

                    let mut case_ids = Vec::with_capacity(case_indices.len());
                    let mut verdicts_out = Vec::with_capacity(case_indices.len());
                    let mut any_failed = false;
                    let mut any_passed = false;
                    let mut all_enabled_passed = true;

                    let mut passed_op_resp: HashSet<(&str, &str)> = HashSet::new();
                    let mut passed_op_resp_check: HashSet<(&str, &str, &str)> = HashSet::new();

                    for &cidx in case_indices {
                        let c = &cases[cidx];
                        let verdict = verdicts
                            .get(c.0.as_str())
                            .map(String::as_str)
                            .unwrap_or("not run");
                        case_ids.push(c.0.clone());
                        verdicts_out.push((c.0.clone(), verdict.to_owned()));
                        if verdict == "failed" {
                            any_failed = true;
                        }
                        if verdict == "passed" {
                            any_passed = true;
                            passed_op_resp.insert((c.1.as_str(), c.2.as_str()));
                            for chk in &c.4 {
                                passed_op_resp_check.insert((
                                    c.1.as_str(),
                                    c.2.as_str(),
                                    chk.as_str(),
                                ));
                            }
                        } else if c.3 {
                            all_enabled_passed = false;
                        }
                    }

                    let status = if any_failed {
                        "failed"
                    } else if !any_passed {
                        "not covered"
                    } else {
                        let covered = req.2.iter().all(|cover| {
                            cover.1.iter().all(|resp| {
                                if cover.2.is_empty() {
                                    passed_op_resp
                                        .contains(&(cover.0.as_str(), resp.as_str()))
                                } else {
                                    cover.2.iter().all(|chk| {
                                        passed_op_resp_check.contains(&(
                                            cover.0.as_str(),
                                            resp.as_str(),
                                            chk.as_str(),
                                        ))
                                    })
                                }
                            })
                        });
                        if covered && all_enabled_passed {
                            "verified"
                        } else {
                            "partially covered"
                        }
                    };

                    (req.0.clone(), status.to_owned(), case_ids, verdicts_out)
                })
                .collect();

            (rows, untraced_tests, operations_without_requirements)
        });
        Ok(out)
    }

    #[pyfunction]
    fn trace_cases_batch_json(payload_json: &str) -> PyResult<Vec<Vec<String>>> {
        trace_cases_batch_core(payload_json).map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn trace_cases_batch_native(
        py: Python<'_>,
        requirements: Vec<ReqNativeTuple>,
        cases: Vec<CaseTraceTuple>,
    ) -> PyResult<Vec<Vec<String>>> {
        let out = py.allow_threads(move || {
            let mut wildcard_index: HashMap<(&str, &str), Vec<&str>> = HashMap::new();
            let mut check_index: HashMap<(&str, &str, &str), Vec<&str>> = HashMap::new();

            for (req_id, method, covers) in &requirements {
                if method != "test" && method != "demonstration" {
                    continue;
                }
                let rid = req_id.as_str();
                for (op_id, responses, checks) in covers {
                    let op = op_id.as_str();
                    for resp in responses {
                        if checks.is_empty() {
                            wildcard_index.entry((op, resp.as_str())).or_default().push(rid);
                        } else {
                            for chk in checks {
                                check_index
                                    .entry((op, resp.as_str(), chk.as_str()))
                                    .or_default()
                                    .push(rid);
                            }
                        }
                    }
                }
            }

            cases
                .par_iter()
                .map(|(op_id, expected_status, checks)| {
                    let mut matched: BTreeSet<&str> = BTreeSet::new();
                    if let Some(rids) =
                        wildcard_index.get(&(op_id.as_str(), expected_status.as_str()))
                    {
                        matched.extend(rids.iter().copied());
                    }
                    for chk in checks {
                        if let Some(rids) = check_index.get(&(
                            op_id.as_str(),
                            expected_status.as_str(),
                            chk.as_str(),
                        )) {
                            matched.extend(rids.iter().copied());
                        }
                    }
                    matched.into_iter().map(str::to_owned).collect()
                })
                .collect()
        });
        Ok(out)
    }

    #[pyfunction]
    fn diff_json_bodies(
        old_json: &str,
        new_json: &str,
    ) -> PyResult<Vec<BodyDiffEntry>> {
        diff_json_bodies_core(old_json, new_json).map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn diff_py_bodies(
        old: &Bound<'_, PyAny>,
        new: &Bound<'_, PyAny>,
    ) -> PyResult<Vec<BodyDiffEntry>> {
        let mut entries = Vec::new();
        py_diff_values(old, new, "/", &mut entries)?;
        Ok(entries)
    }

    #[pyfunction]
    fn diff_json_bodies_batch(
        py: Python<'_>,
        pairs: Vec<(String, String)>,
    ) -> PyResult<Vec<Vec<BodyDiffEntry>>> {
        py.allow_threads(move || diff_json_bodies_batch_core(&pairs))
            .map_err(PyValueError::new_err)
    }

    #[pyfunction]
    fn diff_py_bodies_batch(
        pairs: &Bound<'_, PyList>,
    ) -> PyResult<Vec<Vec<BodyDiffEntry>>> {
        let mut out = Vec::with_capacity(pairs.len());
        for pair in pairs.iter() {
            let tup = pair.downcast::<PyTuple>()?;
            if tup.len() != 2 {
                return Err(PyValueError::new_err("each pair must be a 2-tuple"));
            }
            let old = tup.get_item(0)?;
            let new = tup.get_item(1)?;
            let mut entries = Vec::new();
            py_diff_values(&old, &new, "/", &mut entries)?;
            out.push(entries);
        }
        Ok(out)
    }

    #[pymodule]
    fn vv_fast(m: &Bound<'_, PyModule>) -> PyResult<()> {
        m.add_function(wrap_pyfunction!(resolve_refs_json, m)?)?;
        m.add_function(wrap_pyfunction!(resolve_refs_py, m)?)?;
        m.add_function(wrap_pyfunction!(has_unresolved_refs_json, m)?)?;
        m.add_function(wrap_pyfunction!(validate_schema_json, m)?)?;
        m.add_function(wrap_pyfunction!(validate_schema_py, m)?)?;
        m.add_function(wrap_pyfunction!(validate_schema_batch_json, m)?)?;
        m.add_function(wrap_pyfunction!(validate_schema_batch_py, m)?)?;
        m.add_function(wrap_pyfunction!(build_traceability_matrix_json, m)?)?;
        m.add_function(wrap_pyfunction!(build_traceability_matrix_native, m)?)?;
        m.add_function(wrap_pyfunction!(trace_cases_batch_json, m)?)?;
        m.add_function(wrap_pyfunction!(trace_cases_batch_native, m)?)?;
        m.add_function(wrap_pyfunction!(diff_json_bodies, m)?)?;
        m.add_function(wrap_pyfunction!(diff_py_bodies, m)?)?;
        m.add_function(wrap_pyfunction!(diff_json_bodies_batch, m)?)?;
        m.add_function(wrap_pyfunction!(diff_py_bodies_batch, m)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_refs_escape_siblings_and_cycles() {
        let doc = r##"{"openapi":"3.1.0","defs":{"a/b~c":[{"type":"string","maxLength":8}]},"schema":{"$ref":"#/defs/a~1b~0c/0","minLength":2}}"##;
        let out: Value = serde_json::from_str(&resolve_refs_json_core(doc).unwrap()).unwrap();
        assert!(out["schema"].get("allOf").is_some());

        let doc30 = doc.replace("3.1.0", "3.0.3");
        let out30: Value = serde_json::from_str(&resolve_refs_json_core(&doc30).unwrap()).unwrap();
        assert_eq!(out30["schema"]["maxLength"], 8);
        assert!(out30["schema"].get("minLength").is_none());

        let cyc = r##"{"a":{"$ref":"#/a"}}"##;
        assert!(resolve_refs_json_core(cyc).unwrap_err().contains("recursive"));

        let remote = r##"{"a":{"$ref":"https://example.invalid/x.json"}}"##;
        assert!(resolve_refs_json_core(remote).unwrap_err().contains("local"));

        let bad_sib = r##"{"a":false,"b":{"$ref":"#/a","type":"string"}}"##;
        assert!(resolve_refs_json_core(bad_sib)
            .unwrap_err()
            .contains("object target"));
    }

    #[test]
    fn test_validate_schema_contract_rules() {
        let schema = r#"{"type":"object","required":["id","name"],"additionalProperties":false,"properties":{"id":{"type":"integer","minimum":1},"name":{"type":"string","minLength":2,"maxLength":8,"pattern":"^[a-z]+$"}}}"#;
        match validate_schema_json_core(r#"{"id":1,"name":"widget"}"#, schema, "body", false)
            .unwrap()
        {
            ValidateOutcome::Errors(errs) => assert!(errs.is_empty(), "got {errs:?}"),
            ValidateOutcome::Unsupported => panic!("should be supported"),
        }
        match validate_schema_json_core(
            r#"{"id":0,"name":"TOO_LONG_NAME","extra":true}"#,
            schema,
            "body",
            false,
        )
        .unwrap()
        {
            ValidateOutcome::Errors(errs) => {
                assert!(errs.iter().any(|e| e.contains("/id [minimum]")));
                assert!(errs.iter().any(|e| e.contains("/name [maxLength]")));
                assert!(errs.iter().any(|e| e.contains("/name [pattern]")));
                assert!(errs.iter().any(|e| e.contains("[additionalProperties]")));
            }
            ValidateOutcome::Unsupported => panic!("should be supported"),
        }
    }

    #[test]
    fn test_traceability_matrix_o1() {
        let payload = r#"{
            "operations": ["opA", "opB"],
            "requirements": [
                {"id": "REQ-001", "verification_method": "test", "covers": [{"operation_id": "opA", "responses": ["200"], "checks": ["happy-path"]}]},
                {"id": "REQ-002", "verification_method": "test", "covers": [{"operation_id": "opA", "responses": ["422"], "checks": []}]}
            ],
            "cases": [
                {"id": "TC-1", "operation_id": "opA", "expected_status": "200", "enabled": true, "checks": ["happy-path"], "requirement_ids": ["REQ-001"]},
                {"id": "TC-2", "operation_id": "opA", "expected_status": "422", "enabled": true, "checks": ["boundary"], "requirement_ids": ["REQ-002"]},
                {"id": "TC-3", "operation_id": "opB", "expected_status": "200", "enabled": true, "checks": ["happy-path"], "requirement_ids": []}
            ],
            "verdicts": {"TC-1": "passed", "TC-2": "failed", "TC-3": "passed"}
        }"#;
        let out: Value =
            serde_json::from_str(&build_traceability_matrix_core(payload).unwrap()).unwrap();
        assert_eq!(out["rows"][0]["status"], "verified");
        assert_eq!(out["rows"][1]["status"], "failed");
        assert_eq!(out["untraced_tests"], serde_json::json!(["TC-3"]));
        assert_eq!(out["operations_without_requirements"], serde_json::json!(["opB"]));
    }

    #[test]
    fn test_diff_json_bodies() {
        let old = r#"{"id":1,"name":"alpha","tags":["a","b"],"meta":{"v":1}}"#;
        let new = r#"{"id":1,"name":"beta","tags":["a","b","c"],"extra":true}"#;
        let diffs = diff_json_bodies_core(old, new).unwrap();
        assert!(diffs.iter().any(|(p, k, _, _)| p == "/name" && k == "changed"));
        assert!(diffs.iter().any(|(p, k, _, _)| p == "/tags/2" && k == "added"));
        assert!(diffs.iter().any(|(p, k, _, _)| p == "/meta" && k == "removed"));
        assert!(diffs.iter().any(|(p, k, _, _)| p == "/extra" && k == "added"));
        assert!(diff_json_bodies_core(old, old).unwrap().is_empty());
    }
}
