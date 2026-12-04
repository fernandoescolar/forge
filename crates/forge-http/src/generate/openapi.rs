//! `.http` requests from an OpenAPI document: OpenAPI 3.x or Swagger 2.0, in JSON or YAML.
//!
//! The first server becomes `@baseUrl`. Each operation becomes a request named after its
//! `operationId`, under a `###` line with its summary; path and query parameters become
//! `{{variables}}`, declared at the top with an example value; a JSON body comes from the
//! operation's example or is built from its schema (`$ref`s followed, not too deep); bearer
//! and API-key security become a header with a `{{token}}`/`{{apiKey}}` variable.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value, json};

const METHODS: &[&str] = &["get", "post", "put", "patch", "delete", "head", "options"];
const MAX_DEPTH: usize = 6;

/// The document's title, and the `.http` file for it.
pub fn to_http(text: &str) -> Result<(String, String)> {
    let doc: Value = match serde_json::from_str(text) {
        Ok(doc) => doc,
        Err(_) => serde_yaml::from_str(text).context("the document is neither JSON nor YAML")?,
    };
    if doc.get("openapi").is_none() && doc.get("swagger").is_none() {
        bail!("not an OpenAPI or Swagger document (no `openapi` or `swagger` field)");
    }
    let swagger2 = doc.get("swagger").is_some();
    let title = doc.pointer("/info/title").and_then(Value::as_str).unwrap_or("API").trim().to_string();
    let base_url = base_url(&doc, swagger2);
    let security = security_headers(&doc, swagger2);

    let mut variables: BTreeMap<String, String> = BTreeMap::new();
    let mut requests = String::new();
    let mut names: Vec<String> = Vec::new();
    let paths = doc.get("paths").and_then(Value::as_object).cloned().unwrap_or_default();
    for (path, item) in &paths {
        let shared: Vec<Value> = item.get("parameters").and_then(Value::as_array).cloned().unwrap_or_default();
        for method in METHODS {
            let Some(operation) = item.get(*method) else { continue };
            let parameters: Vec<Value> = shared.iter().chain(operation.get("parameters").and_then(Value::as_array).into_iter().flatten()).map(|p| resolve(&doc, p).clone()).collect();
            let mut url = format!("{{{{baseUrl}}}}{}", path_template(path));
            let mut query = Vec::new();
            let mut headers: Vec<(String, String)> = Vec::new();
            for parameter in &parameters {
                let Some(name) = parameter.get("name").and_then(Value::as_str) else { continue };
                let variable = variable_name(name);
                let example = parameter_example(&doc, parameter, swagger2);
                match parameter.get("in").and_then(Value::as_str) {
                    Some("path") => {
                        variables.entry(variable.clone()).or_insert(example);
                    }
                    Some("query") if parameter.get("required").and_then(Value::as_bool).unwrap_or(false) => {
                        variables.entry(variable.clone()).or_insert(example);
                        query.push(format!("{name}={{{{{variable}}}}}"));
                    }
                    Some("header") if parameter.get("required").and_then(Value::as_bool).unwrap_or(false) => {
                        variables.entry(variable.clone()).or_insert(example);
                        headers.push((name.to_string(), format!("{{{{{variable}}}}}")));
                    }
                    _ => {}
                }
            }
            if !query.is_empty() {
                url.push('?');
                url.push_str(&query.join("&"));
            }
            let operation_security = operation.get("security").and_then(Value::as_array).map(|s| s.is_empty());
            if operation_security != Some(true) {
                headers.extend(security.iter().cloned());
            }
            let body = request_body(&doc, operation, &parameters, swagger2);
            if body.is_some() {
                headers.push(("Content-Type".into(), "application/json".into()));
            }
            if wants_json(operation, swagger2, &doc) {
                headers.push(("Accept".into(), "application/json".into()));
            }

            let summary = operation.get("summary").and_then(Value::as_str).or_else(|| operation.get("description").and_then(Value::as_str)).map(|s| s.lines().next().unwrap_or("").trim().to_string());
            let mut name = operation.get("operationId").and_then(Value::as_str).map(variable_name).unwrap_or_else(|| variable_name(&format!("{method}_{path}")));
            while names.contains(&name) {
                name.push('_');
            }
            names.push(name.clone());
            let _ = writeln!(requests, "### {}", summary.filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{} {path}", method.to_uppercase())));
            let _ = writeln!(requests, "# @name {name}");
            let _ = writeln!(requests, "{} {url}", method.to_uppercase());
            for (header, value) in headers {
                let _ = writeln!(requests, "{header}: {value}");
            }
            if let Some(body) = body {
                let _ = writeln!(requests, "\n{}", serde_json::to_string_pretty(&body).unwrap_or_default());
            }
            requests.push('\n');
        }
    }
    if names.is_empty() {
        bail!("the document has no operations");
    }

    let mut out = String::new();
    let _ = writeln!(out, "# {title}, generated from its OpenAPI document by Forge.\n");
    let _ = writeln!(out, "@baseUrl = {base_url}");
    for (scheme_variable, _) in security_variables(&security) {
        let _ = writeln!(out, "@{scheme_variable} = ");
    }
    for (name, value) in &variables {
        let _ = writeln!(out, "@{name} = {value}");
    }
    out.push('\n');
    out.push_str(requests.trim_end());
    out.push('\n');
    Ok((title, out))
}

/// `servers[0].url` (its `{variables}` filled with their defaults), or Swagger's
/// `schemes`/`host`/`basePath`.
fn base_url(doc: &Value, swagger2: bool) -> String {
    if swagger2 {
        let scheme = doc.pointer("/schemes/0").and_then(Value::as_str).unwrap_or("https");
        let host = doc.get("host").and_then(Value::as_str).unwrap_or("localhost");
        let base = doc.get("basePath").and_then(Value::as_str).unwrap_or("");
        return format!("{scheme}://{host}{}", base.trim_end_matches('/'));
    }
    let Some(server) = doc.pointer("/servers/0") else { return "http://localhost".into() };
    let mut url = server.get("url").and_then(Value::as_str).unwrap_or("http://localhost").to_string();
    if let Some(vars) = server.get("variables").and_then(Value::as_object) {
        for (name, var) in vars {
            let default = var.get("default").and_then(Value::as_str).unwrap_or_default();
            url = url.replace(&format!("{{{name}}}"), default);
        }
    }
    if url.starts_with('/') {
        url = format!("http://localhost{url}");
    }
    url.trim_end_matches('/').to_string()
}

/// The headers the document's global security asks for, from its schemes.
fn security_headers(doc: &Value, swagger2: bool) -> Vec<(String, String)> {
    let schemes = if swagger2 { doc.get("securityDefinitions") } else { doc.pointer("/components/securitySchemes") };
    let Some(schemes) = schemes.and_then(Value::as_object) else { return Vec::new() };
    let required: Vec<String> = doc.get("security").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).flat_map(|o| o.keys().cloned()).collect();
    let mut headers = Vec::new();
    for name in required {
        let Some(scheme) = schemes.get(&name) else { continue };
        let kind = scheme.get("type").and_then(Value::as_str).unwrap_or_default();
        let scheme_name = scheme.get("scheme").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "http" if scheme_name.eq_ignore_ascii_case("bearer") => headers.push(("Authorization".into(), "Bearer {{token}}".into())),
            "http" if scheme_name.eq_ignore_ascii_case("basic") => headers.push(("Authorization".into(), "Basic {{username}} {{password}}".into())),
            "oauth2" | "openIdConnect" => headers.push(("Authorization".into(), "Bearer {{token}}".into())),
            "basic" => headers.push(("Authorization".into(), "Basic {{username}} {{password}}".into())),
            "apiKey" if scheme.get("in").and_then(Value::as_str) == Some("header") => {
                let header = scheme.get("name").and_then(Value::as_str).unwrap_or("X-API-Key");
                headers.push((header.to_string(), "{{apiKey}}".into()));
            }
            _ => {}
        }
    }
    headers.dedup();
    headers
}

/// The variables the security headers use, to declare.
fn security_variables(headers: &[(String, String)]) -> Vec<(String, ())> {
    let mut names = Vec::new();
    for (_, value) in headers {
        for name in ["token", "username", "password", "apiKey"] {
            if value.contains(&format!("{{{{{name}}}}}")) && !names.iter().any(|(n, _)| n == name) {
                names.push((name.to_string(), ()));
            }
        }
    }
    names
}

/// `/pets/{petId}` → `/pets/{{petId}}`.
fn path_template(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else { break };
        let name = &rest[open + 1..open + close];
        let _ = write!(out, "{{{{{}}}}}", variable_name(name));
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// A name usable as a variable: letters, digits and `_`.
pub(crate) fn variable_name(name: &str) -> String {
    let mut out: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    while out.contains("__") {
        out = out.replace("__", "_");
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() { "value".into() } else { out }
}

/// Follows a `$ref` within the document.
fn resolve<'a>(doc: &'a Value, value: &'a Value) -> &'a Value {
    let mut current = value;
    for _ in 0..MAX_DEPTH {
        let Some(reference) = current.get("$ref").and_then(Value::as_str) else { return current };
        let Some(pointer) = reference.strip_prefix('#') else { return current };
        match doc.pointer(pointer) {
            Some(target) => current = target,
            None => return current,
        }
    }
    current
}

fn parameter_example(doc: &Value, parameter: &Value, swagger2: bool) -> String {
    if let Some(example) = parameter.get("example") {
        return scalar_text(example);
    }
    let schema = if swagger2 { parameter.clone() } else { parameter.get("schema").map(|s| resolve(doc, s).clone()).unwrap_or(Value::Null) };
    scalar_text(&sample(doc, &schema, 0))
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The JSON body of an operation, when it takes JSON.
fn request_body(doc: &Value, operation: &Value, parameters: &[Value], swagger2: bool) -> Option<Value> {
    if swagger2 {
        let body = parameters.iter().find(|p| p.get("in").and_then(Value::as_str) == Some("body"))?;
        let schema = body.get("schema").map(|s| resolve(doc, s).clone()).unwrap_or(Value::Null);
        return Some(sample(doc, &schema, 0));
    }
    let body = resolve(doc, operation.get("requestBody")?);
    let content = body.get("content")?.as_object()?;
    let (_, media) = content.iter().find(|(kind, _)| kind.contains("json"))?;
    if let Some(example) = media.get("example") {
        return Some(example.clone());
    }
    if let Some(example) = media.get("examples").and_then(Value::as_object).and_then(|e| e.values().next()) {
        let example = resolve(doc, example);
        if let Some(value) = example.get("value") {
            return Some(value.clone());
        }
    }
    let schema = media.get("schema").map(|s| resolve(doc, s).clone()).unwrap_or(Value::Null);
    Some(sample(doc, &schema, 0))
}

/// Whether the operation answers JSON.
fn wants_json(operation: &Value, swagger2: bool, doc: &Value) -> bool {
    if swagger2 {
        let produces = operation.get("produces").or_else(|| doc.get("produces"));
        return produces.and_then(Value::as_array).is_some_and(|p| p.iter().filter_map(Value::as_str).any(|m| m.contains("json")));
    }
    operation.get("responses").and_then(Value::as_object).into_iter().flat_map(|r| r.values()).filter_map(|r| resolve(doc, r).get("content").and_then(Value::as_object)).any(|c| c.keys().any(|k| k.contains("json")))
}

/// A value that fits `schema`: its example or default when it has one.
fn sample(doc: &Value, schema: &Value, depth: usize) -> Value {
    let schema = resolve(doc, schema);
    if depth > MAX_DEPTH {
        return Value::Null;
    }
    if let Some(example) = schema.get("example").or_else(|| schema.get("default")) {
        return example.clone();
    }
    if let Some(first) = schema.get("enum").and_then(Value::as_array).and_then(|e| e.first()) {
        return first.clone();
    }
    for combinator in ["allOf", "oneOf", "anyOf"] {
        if let Some(parts) = schema.get(combinator).and_then(Value::as_array) {
            if combinator == "allOf" {
                let mut merged = Map::new();
                for part in parts {
                    if let Value::Object(object) = sample(doc, part, depth + 1) {
                        merged.extend(object);
                    }
                }
                return Value::Object(merged);
            }
            if let Some(first) = parts.first() {
                return sample(doc, first, depth + 1);
            }
        }
    }
    let kind = match schema.get("type") {
        Some(Value::String(kind)) => kind.as_str(),
        // OpenAPI 3.1: `type: [string, "null"]`.
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).find(|k| *k != "null").unwrap_or("string"),
        _ if schema.get("properties").is_some() => "object",
        _ if schema.get("items").is_some() => "array",
        _ => "",
    };
    let format = schema.get("format").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "object" => {
            let mut object = Map::new();
            for (name, property) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
                if property.get("readOnly").and_then(Value::as_bool).unwrap_or(false) {
                    continue;
                }
                object.insert(name.clone(), sample(doc, property, depth + 1));
            }
            Value::Object(object)
        }
        "array" => match schema.get("items") {
            Some(items) => json!([sample(doc, items, depth + 1)]),
            None => json!([]),
        },
        "integer" => json!(0),
        "number" => json!(0.0),
        "boolean" => json!(false),
        "string" => match format {
            "date-time" => json!("2024-01-01T00:00:00Z"),
            "date" => json!("2024-01-01"),
            "uuid" => json!("00000000-0000-0000-0000-000000000000"),
            "email" => json!("user@example.com"),
            "uri" | "url" => json!("https://example.com"),
            _ => json!("string"),
        },
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PETSTORE: &str = r##"
openapi: 3.0.3
info:
  title: Petstore
servers:
  - url: https://{env}.example.com/v1
    variables:
      env:
        default: api
security:
  - bearer: []
components:
  securitySchemes:
    bearer:
      type: http
      scheme: bearer
  schemas:
    Pet:
      type: object
      properties:
        id: { type: integer, readOnly: true }
        name: { type: string, example: Rex }
        tag: { type: string }
        born: { type: string, format: date }
paths:
  /pets:
    get:
      operationId: listPets
      summary: List all pets
      parameters:
        - { name: limit, in: query, required: true, schema: { type: integer, example: 10 } }
        - { name: offset, in: query, schema: { type: integer } }
      responses:
        "200": { description: ok, content: { application/json: { schema: { type: array, items: { $ref: "#/components/schemas/Pet" } } } } }
    post:
      operationId: createPet
      requestBody:
        content:
          application/json:
            schema: { $ref: "#/components/schemas/Pet" }
      responses: { "201": { description: created } }
  /pets/{petId}:
    parameters:
      - { name: petId, in: path, required: true, schema: { type: string, format: uuid } }
    delete:
      operationId: deletePet
      security: []
      responses: { "204": { description: gone } }
"##;

    #[test]
    fn writes_requests_for_every_operation() {
        let (title, http) = to_http(PETSTORE).unwrap();
        assert_eq!(title, "Petstore");
        assert!(http.contains("@baseUrl = https://api.example.com/v1\n"), "{http}");
        assert!(http.contains("@token = \n"));
        assert!(http.contains("@limit = 10\n"));
        assert!(http.contains("@petId = 00000000-0000-0000-0000-000000000000\n"));
        assert!(http.contains("### List all pets\n# @name listPets\nGET {{baseUrl}}/pets?limit={{limit}}\nAuthorization: Bearer {{token}}\nAccept: application/json\n"), "{http}");
        assert!(http.contains("POST {{baseUrl}}/pets\nAuthorization: Bearer {{token}}\nContent-Type: application/json\n\n{\n  \"name\": \"Rex\",\n  \"tag\": \"string\",\n  \"born\": \"2024-01-01\"\n}\n"), "{http}");
        // No security on this one.
        assert!(http.contains("# @name deletePet\nDELETE {{baseUrl}}/pets/{{petId}}\n"), "{http}");
        // What it writes parses as requests.
        assert_eq!(crate::parse::requests(&http).len(), 3);
    }

    #[test]
    fn reads_swagger_2() {
        let doc = r#"{"swagger": "2.0", "info": {"title": "Old"}, "host": "old.example.com", "basePath": "/api", "schemes": ["http"],
            "paths": {"/items": {"post": {"operationId": "add", "parameters": [{"in": "body", "name": "item", "schema": {"type": "object", "properties": {"n": {"type": "integer"}}}}]}}}}"#;
        let (_, http) = to_http(doc).unwrap();
        assert!(http.contains("@baseUrl = http://old.example.com/api\n"));
        assert!(http.contains("POST {{baseUrl}}/items\nContent-Type: application/json\n\n{\n  \"n\": 0\n}"), "{http}");
    }

    #[test]
    fn refuses_other_documents() {
        assert!(to_http("{\"name\": \"package\"}").is_err());
        assert!(to_http("not: [valid").is_err());
    }
}
