//! Pre-parse compatibility normalization for OpenAPI 3.1 documents.
//!
//! `openapiv3` 2.2 implements the OpenAPI 3.0 object model, which rejects or
//! silently drops a handful of JSON Schema 2020-12 constructs used by 3.1
//! documents. This module rewrites those constructs into their closest 3.0
//! shape before deserialization, and resolves local `components.pathItems`
//! path-item references.
//!
//! Normalization never rejects a document: constructs that cannot be
//! represented in 3.0 are mapped to the nearest valid shape and the original
//! value is retained under an `x-octra-*` extension where practical. Anything
//! this module does not recognize is left untouched for the parser to judge.
//!
//! Only known schema positions are walked. Example and enum payloads are never
//! rewritten, so a `type` key inside `example`/`examples` data stays intact.

use serde_json::{Map, Value};

/// Maximum recursion depth for the structural walk; deeper values are left
/// untouched (the parser decides whether they are valid).
const MAX_WALK_DEPTH: usize = 128;
/// Maximum number of chained path-item `$ref` hops resolved per path.
const MAX_PATH_ITEM_REF_DEPTH: usize = 8;
/// Only local path-item references are resolved; external ones are out of
/// scope and stay untouched for the existing external-reference resolver.
const PATH_ITEM_REF_PREFIX: &str = "#/components/pathItems/";

/// Normalizes an OpenAPI document in place before `openapiv3` parsing.
///
/// `webhooks`, `jsonSchemaDialect`, and `components.pathItems` are left in
/// place for future work; `openapiv3` ignores unknown root/component keys, so
/// carrying them is harmless.
pub(crate) fn normalize_document(document: &mut Value) {
    resolve_path_item_refs(document);

    let Some(root) = document.as_object_mut() else {
        return;
    };
    if let Some(paths) = root.get_mut("paths") {
        normalize_paths(paths);
    }
    if let Some(components) = root.get_mut("components") {
        normalize_components(components);
    }
}

// ----- local path-item references ----------------------------------------

fn resolve_path_item_refs(document: &mut Value) {
    let Some(path_items) = document
        .get("components")
        .and_then(|components| components.get("pathItems"))
        .cloned()
    else {
        return;
    };
    let Some(paths) = document.get_mut("paths").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, item) in paths.iter_mut() {
        if !key.starts_with('/') {
            continue;
        }
        resolve_path_item_ref(item, &path_items, 0);
    }
}

/// Replaces a path item `$ref` to `components.pathItems` with the referenced
/// item, letting sibling keys win over the referenced object. Reference chains
/// are followed up to [`MAX_PATH_ITEM_REF_DEPTH`] hops.
fn resolve_path_item_ref(item: &mut Value, path_items: &Value, depth: usize) {
    if depth >= MAX_PATH_ITEM_REF_DEPTH {
        return;
    }
    let Some(reference) = item
        .as_object()
        .and_then(|object| object.get("$ref"))
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let Some(pointer) = reference.strip_prefix(PATH_ITEM_REF_PREFIX) else {
        return;
    };
    let Some(resolved) = resolve_pointer(path_items, pointer) else {
        return;
    };

    let mut merged = resolved.clone();
    let (Some(target), Some(siblings)) = (merged.as_object_mut(), item.as_object()) else {
        return;
    };
    for (key, value) in siblings {
        if key != "$ref" {
            target.insert(key.clone(), value.clone());
        }
    }
    *item = merged;
    resolve_path_item_ref(item, path_items, depth + 1);
}

/// Resolves a JSON Pointer (after the `#/components/pathItems/` prefix),
/// including `~0`/`~1` escaping and percent-decoding.
fn resolve_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.is_empty() {
        return None;
    }
    let mut current = root;
    for token in pointer.split('/') {
        let token = decode_pointer_token(token);
        current = match current {
            Value::Object(object) => object.get(&token)?,
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn decode_pointer_token(token: &str) -> String {
    let decoded = percent_decode(token);
    decoded.replace("~1", "/").replace("~0", "~")
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            decoded.push(high * 16 + low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ----- structural walk ----------------------------------------------------

fn normalize_paths(paths: &mut Value) {
    let Some(paths) = paths.as_object_mut() else {
        return;
    };
    for (key, item) in paths.iter_mut() {
        if key.starts_with('/') {
            normalize_path_item(item, 0);
        }
    }
}

fn normalize_path_item(item: &mut Value, depth: usize) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Some(object) = item.as_object_mut() else {
        return;
    };
    if let Some(parameters) = object.get_mut("parameters") {
        normalize_parameter_array(parameters, depth);
    }
    for method in [
        "get", "put", "post", "delete", "options", "head", "patch", "trace",
    ] {
        if let Some(operation) = object.get_mut(method) {
            normalize_operation(operation, depth + 1);
        }
    }
}

fn normalize_operation(operation: &mut Value, depth: usize) {
    let Some(object) = operation.as_object_mut() else {
        return;
    };
    if let Some(parameters) = object.get_mut("parameters") {
        normalize_parameter_array(parameters, depth);
    }
    if let Some(request_body) = object.get_mut("requestBody") {
        normalize_request_body(request_body, depth);
    }
    if let Some(responses) = object.get_mut("responses") {
        normalize_responses(responses, depth);
    }
    if let Some(callbacks) = object.get_mut("callbacks").and_then(Value::as_object_mut) {
        for callback in callbacks.values_mut() {
            normalize_callback(callback, depth + 1);
        }
    }
}

fn normalize_parameter_array(parameters: &mut Value, depth: usize) {
    let Some(parameters) = parameters.as_array_mut() else {
        return;
    };
    for parameter in parameters {
        normalize_parameter(parameter, depth);
    }
}

fn normalize_parameter(parameter: &mut Value, depth: usize) {
    let Some(object) = parameter.as_object_mut() else {
        return;
    };
    if let Some(schema) = object.get_mut("schema") {
        normalize_schema(schema, depth);
    }
    if let Some(content) = object.get_mut("content") {
        normalize_content(content, depth);
    }
}

fn normalize_header(header: &mut Value, depth: usize) {
    normalize_parameter(header, depth);
}

fn normalize_content(content: &mut Value, depth: usize) {
    let Some(content) = content.as_object_mut() else {
        return;
    };
    for (media_type, media) in content.iter_mut() {
        if media_type.starts_with("x-") {
            continue;
        }
        let Some(media) = media.as_object_mut() else {
            continue;
        };
        if let Some(schema) = media.get_mut("schema") {
            normalize_schema(schema, depth);
        }
    }
}

fn normalize_request_body(request_body: &mut Value, depth: usize) {
    let Some(object) = request_body.as_object_mut() else {
        return;
    };
    if let Some(content) = object.get_mut("content") {
        normalize_content(content, depth);
    }
}

fn normalize_responses(responses: &mut Value, depth: usize) {
    let Some(responses) = responses.as_object_mut() else {
        return;
    };
    for (status, response) in responses.iter_mut() {
        if status.starts_with("x-") {
            continue;
        }
        normalize_response(response, depth);
    }
}

fn normalize_response(response: &mut Value, depth: usize) {
    let Some(object) = response.as_object_mut() else {
        return;
    };
    if let Some(content) = object.get_mut("content") {
        normalize_content(content, depth);
    }
    if let Some(headers) = object.get_mut("headers").and_then(Value::as_object_mut) {
        for header in headers.values_mut() {
            normalize_header(header, depth);
        }
    }
}

fn normalize_callback(callback: &mut Value, depth: usize) {
    let Some(callback) = callback.as_object_mut() else {
        return;
    };
    for (expression, path_item) in callback.iter_mut() {
        if expression.starts_with("x-") {
            continue;
        }
        normalize_path_item(path_item, depth);
    }
}

fn normalize_components(components: &mut Value) {
    let Some(components) = components.as_object_mut() else {
        return;
    };
    if let Some(schemas) = components.get_mut("schemas").and_then(Value::as_object_mut) {
        for schema in schemas.values_mut() {
            normalize_schema(schema, 0);
        }
    }
    if let Some(parameters) = components
        .get_mut("parameters")
        .and_then(Value::as_object_mut)
    {
        for parameter in parameters.values_mut() {
            normalize_parameter(parameter, 0);
        }
    }
    if let Some(headers) = components.get_mut("headers").and_then(Value::as_object_mut) {
        for header in headers.values_mut() {
            normalize_header(header, 0);
        }
    }
    if let Some(request_bodies) = components
        .get_mut("requestBodies")
        .and_then(Value::as_object_mut)
    {
        for request_body in request_bodies.values_mut() {
            normalize_request_body(request_body, 0);
        }
    }
    if let Some(responses) = components
        .get_mut("responses")
        .and_then(Value::as_object_mut)
    {
        for response in responses.values_mut() {
            normalize_response(response, 0);
        }
    }
    if let Some(callbacks) = components
        .get_mut("callbacks")
        .and_then(Value::as_object_mut)
    {
        for callback in callbacks.values_mut() {
            normalize_callback(callback, 0);
        }
    }
}

// ----- schema normalization ----------------------------------------------

fn normalize_schema(schema: &mut Value, depth: usize) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    match schema {
        // Boolean schemas are valid JSON Schema but not part of the 3.0
        // object model. `true` accepts anything; `false` accepts nothing.
        Value::Bool(true) => *schema = Value::Object(Map::new()),
        Value::Bool(false) => {
            let mut object = Map::new();
            object.insert("not".into(), Value::Object(Map::new()));
            *schema = Value::Object(object);
        }
        Value::Object(object) => normalize_schema_object(object, depth),
        _ => {}
    }
}

fn normalize_schema_object(object: &mut Map<String, Value>, depth: usize) {
    normalize_type_keyword(object);
    normalize_exclusive_bound(object, "exclusiveMinimum", "minimum");
    normalize_exclusive_bound(object, "exclusiveMaximum", "maximum");
    normalize_const(object);
    normalize_schema_examples(object);
    move_keyword(object, "contentMediaType", "x-contentMediaType");
    move_keyword(object, "contentEncoding", "x-contentEncoding");

    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        for schema in properties.values_mut() {
            normalize_schema(schema, depth + 1);
        }
    }
    // `additionalProperties` already accepts booleans in 3.0, so only object
    // values are schemas to walk.
    if let Some(additional) = object.get_mut("additionalProperties")
        && additional.is_object()
    {
        normalize_schema(additional, depth + 1);
    }
    for key in ["items", "not", "contains"] {
        if let Some(schema) = object.get_mut(key) {
            normalize_schema(schema, depth + 1);
        }
    }
    for key in ["allOf", "oneOf", "anyOf", "prefixItems"] {
        if let Some(Value::Array(schemas)) = object.get_mut(key) {
            for schema in schemas {
                normalize_schema(schema, depth + 1);
            }
        }
    }
}

/// Rewrites a `type` array into one 3.0 type plus markers.
///
/// * `["string", "null"]` -> `type: "string"`, `nullable: true`
/// * `["null"]` -> `type: "string"`, `nullable: true`,
///   `x-octra-null-only: true`
/// * more than one non-null type -> the first non-null type, plus the full
///   original list under `x-octra-union-types`
fn normalize_type_keyword(object: &mut Map<String, Value>) {
    let Some(Value::Array(raw_types)) = object.get("type") else {
        return;
    };
    let mut types: Vec<String> = Vec::with_capacity(raw_types.len());
    for entry in raw_types {
        let Some(name) = entry.as_str() else {
            // Not a valid type array; leave it for the parser to reject.
            return;
        };
        if !types.iter().any(|existing| existing == name) {
            types.push(name.to_string());
        }
    }
    if types.is_empty() {
        // `type: []` constrains nothing; omitting the keyword is the closest
        // 3.0 shape. The empty list is kept for round-trip fidelity.
        object.remove("type");
        object.insert("x-octra-union-types".into(), Value::Array(Vec::new()));
        return;
    }

    let nullable = types.iter().any(|name| name == "null");
    let non_null: Vec<&String> = types
        .iter()
        .filter(|name| name.as_str() != "null")
        .collect();
    match non_null.as_slice() {
        [] => {
            object.insert("type".into(), Value::String("string".into()));
            object.insert("nullable".into(), Value::Bool(true));
            object.insert("x-octra-null-only".into(), Value::Bool(true));
        }
        [single] => {
            object.insert("type".into(), Value::String((*single).clone()));
            if nullable {
                object.insert("nullable".into(), Value::Bool(true));
            }
        }
        [first, ..] => {
            object.insert("type".into(), Value::String((*first).clone()));
            object.insert(
                "x-octra-union-types".into(),
                Value::Array(types.into_iter().map(Value::String).collect()),
            );
            if nullable {
                object.insert("nullable".into(), Value::Bool(true));
            }
        }
    }
}

/// Rewrites a numeric 3.1 `exclusiveMinimum`/`exclusiveMaximum` into the 3.0
/// boolean form. An existing numeric bound is replaced; the exclusive keyword
/// is the stricter declaration in the common case.
fn normalize_exclusive_bound(
    object: &mut Map<String, Value>,
    exclusive_key: &str,
    bound_key: &str,
) {
    let Some(Value::Number(number)) = object.get(exclusive_key) else {
        return;
    };
    let number = number.clone();
    object.insert(bound_key.into(), Value::Number(number));
    object.insert(exclusive_key.into(), Value::Bool(true));
}

/// `const: V` -> `enum: [V]`. When an `enum` already exists, the constant is
/// kept under `x-octra-const` so neither constraint is silently lost.
fn normalize_const(object: &mut Map<String, Value>) {
    let Some(constant) = object.remove("const") else {
        return;
    };
    if object.contains_key("enum") {
        object.insert("x-octra-const".into(), constant);
    } else {
        object.insert("enum".into(), Value::Array(vec![constant]));
    }
}

/// Schema-level `examples: [E, ...]` -> `example: E` plus
/// `x-octra-examples: [E, ...]`. An explicit 3.0 `example` wins.
fn normalize_schema_examples(object: &mut Map<String, Value>) {
    let Some(Value::Array(examples)) = object.get("examples") else {
        return;
    };
    let first = examples.first().cloned();
    let examples = examples.clone();
    object.remove("examples");
    if let Some(first) = first
        && !object.contains_key("example")
    {
        object.insert("example".into(), first);
    }
    object.insert("x-octra-examples".into(), Value::Array(examples));
}

/// Moves a 3.1 schema keyword to its `x-` form, which the body/multipart code
/// already reads. An existing `x-` value wins over the original keyword.
fn move_keyword(object: &mut Map<String, Value>, from: &str, to: &str) {
    let Some(value) = object.remove(from) else {
        return;
    };
    if !value.is_string() {
        object.insert(from.into(), value);
        return;
    }
    if !object.contains_key(to) {
        object.insert(to.into(), value);
    }
}
