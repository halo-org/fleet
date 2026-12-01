//! Arguments mirrored into `Mcp-Param-*` headers, and header value encoding.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use core::fmt;
use serde_json::{Map, Value};

/// The largest integer a mirrored argument may have, 2^53 - 1.
const MAX_INTEGER: i64 = 9_007_199_254_740_991;
const PREFIX: &str = "=?base64?";
const SUFFIX: &str = "?=";

/// An input property whose value a call sends as a header.
#[derive(Debug, PartialEq, Eq)]
pub struct Mirrored {
    path: Vec<String>,
    header: String,
    kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    String,
    Boolean,
    Integer,
}

/// Why the `x-mcp-header` annotations of an input schema are invalid.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidSchema(String);

/// Why an argument cannot be sent as its header.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidArgument(String);

/// Returns the properties an input schema mirrors into headers.
pub fn mirrored(schema: &Value) -> Result<Vec<Mirrored>, InvalidSchema> {
    let mut found = Vec::new();
    walk(schema, Some(&[]), &mut found)?;
    Ok(found)
}

/// Returns the headers that mirror the arguments of a call.
///
/// Absent and null arguments send no header.
pub fn headers(
    mirrored: &[Mirrored],
    arguments: &Map<String, Value>,
) -> Result<Vec<(String, String)>, InvalidArgument> {
    let mut headers = Vec::new();
    for property in mirrored {
        let Some(value) = property.value(arguments) else {
            continue;
        };
        let text = match (property.kind, value) {
            (Kind::String, Value::String(text)) => text.clone(),
            (Kind::Boolean, Value::Bool(value)) => value.to_string(),
            (Kind::Integer, Value::Number(number)) => {
                integer(number).ok_or_else(|| property.invalid())?
            }
            _ => return Err(property.invalid()),
        };
        headers.push((property.header.clone(), encode(&text)));
    }
    Ok(headers)
}

/// Encodes a header value, using the Base64 sentinel when the text is not plain ASCII.
pub fn encode(text: &str) -> String {
    let sentinel = text.starts_with(PREFIX) && text.ends_with(SUFFIX);
    let plain = !sentinel
        && !text.starts_with([' ', '\t'])
        && !text.ends_with([' ', '\t'])
        && text
            .bytes()
            .all(|byte| byte == b'\t' || (b' '..=b'~').contains(&byte));
    if plain {
        text.to_owned()
    } else {
        format!("{PREFIX}{}{SUFFIX}", STANDARD.encode(text))
    }
}

impl Mirrored {
    fn value<'a>(&self, arguments: &'a Map<String, Value>) -> Option<&'a Value> {
        let (last, parents) = self.path.split_last()?;
        let mut object = arguments;
        for key in parents {
            object = object.get(key)?.as_object()?;
        }
        object.get(last).filter(|value| !value.is_null())
    }

    fn invalid(&self) -> InvalidArgument {
        let kind = match self.kind {
            Kind::String => "a string",
            Kind::Boolean => "a boolean",
            Kind::Integer => "an integer from -(2^53 - 1) to 2^53 - 1",
        };
        InvalidArgument(format!("Argument {} must be {kind}.", self.path.join(".")))
    }
}

impl fmt::Display for InvalidSchema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for InvalidArgument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Collects the annotations of a schema and the schemas within it.
///
/// `path` is the property path while only `properties` lead to the schema. Only keywords whose
/// values are schemas are followed.
fn walk(
    schema: &Value,
    path: Option<&[String]>,
    found: &mut Vec<Mirrored>,
) -> Result<(), InvalidSchema> {
    let Value::Object(schema) = schema else {
        return Ok(());
    };
    for (keyword, value) in schema {
        match (keyword.as_str(), value) {
            ("x-mcp-header", _) => annotation(schema, value, path, found)?,
            ("properties", Value::Object(properties)) => {
                for (name, property) in properties {
                    let path = path.map(|path| [path, core::slice::from_ref(name)].concat());
                    walk(property, path.as_deref(), found)?;
                }
            }
            (
                "patternProperties" | "dependentSchemas" | "dependencies" | "$defs" | "definitions",
                Value::Object(schemas),
            ) => {
                for schema in schemas.values() {
                    walk(schema, None, found)?;
                }
            }
            ("allOf" | "anyOf" | "oneOf" | "prefixItems" | "items", Value::Array(schemas)) => {
                for schema in schemas {
                    walk(schema, None, found)?;
                }
            }
            (
                "items"
                | "additionalItems"
                | "unevaluatedItems"
                | "contains"
                | "additionalProperties"
                | "unevaluatedProperties"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contentSchema",
                _,
            ) => walk(value, None, found)?,
            _ => {}
        }
    }
    Ok(())
}

fn annotation(
    schema: &Map<String, Value>,
    name: &Value,
    path: Option<&[String]>,
    found: &mut Vec<Mirrored>,
) -> Result<(), InvalidSchema> {
    let Some(path) = path.filter(|path| !path.is_empty()) else {
        return Err(InvalidSchema(
            "x-mcp-header may only annotate properties reached through properties alone".into(),
        ));
    };
    let property = path.join(".");
    let Some(name) = name.as_str().filter(|name| is_token(name)) else {
        return Err(InvalidSchema(format!(
            "x-mcp-header of {property} is not a header name"
        )));
    };
    let kind = kind(schema.get("type")).ok_or_else(|| {
        InvalidSchema(format!(
            "x-mcp-header of {property} needs a string, boolean or integer type"
        ))
    })?;
    let header = format!("Mcp-Param-{name}");
    if found
        .iter()
        .any(|other| other.header.eq_ignore_ascii_case(&header))
    {
        return Err(InvalidSchema(format!(
            "x-mcp-header {name} is used more than once"
        )));
    }
    found.push(Mirrored {
        path: path.to_vec(),
        header,
        kind,
    });
    Ok(())
}

/// Returns the type of a mirrored property, which may also allow null.
fn kind(schema_type: Option<&Value>) -> Option<Kind> {
    let kind = |name: &str| match name {
        "string" => Some(Kind::String),
        "boolean" => Some(Kind::Boolean),
        "integer" => Some(Kind::Integer),
        _ => None,
    };
    match schema_type? {
        Value::String(name) => kind(name),
        Value::Array(names) => {
            let mut names = names
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()?;
            names.retain(|&name| name != "null");
            match names.as_slice() {
                [name] => kind(name),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Returns whether a name matches the HTTP token syntax.
fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// Formats an integer within the mirrored range in decimal.
fn integer(number: &serde_json::Number) -> Option<String> {
    let integer = number.as_i64().or_else(|| {
        let float = number.as_f64()?;
        let whole = float.fract() == 0.0 && float.abs() <= 9_007_199_254_740_991.0;
        whole.then(|| format!("{float:.0}").parse().ok()).flatten()
    })?;
    (-MAX_INTEGER..=MAX_INTEGER)
        .contains(&integer)
        .then(|| integer.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn send(schema: &Value, arguments: &Value) -> Result<Vec<(String, String)>, InvalidArgument> {
        headers(&mirrored(schema).unwrap(), arguments.as_object().unwrap())
    }

    #[test]
    fn arguments_are_mirrored_by_type() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": { "type": "string", "x-mcp-header": "Region" },
                "dry_run": { "type": "boolean", "x-mcp-header": "Dry-Run" },
                "limit": { "type": ["integer", "null"], "x-mcp-header": "Limit" },
                "account": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer", "x-mcp-header": "Account" },
                    },
                },
                "query": { "type": "string" },
            },
        });

        let all = send(
            &schema,
            &json!({
                "region": "us-west1",
                "dry_run": false,
                "limit": 2.0,
                "account": { "id": -9_007_199_254_740_991_i64 },
                "query": "SELECT 1",
            }),
        )
        .unwrap();
        let some = send(
            &schema,
            &json!({ "region": "", "limit": null, "account": 1 }),
        )
        .unwrap();

        assert_eq!(
            all,
            [
                ("Mcp-Param-Account", "-9007199254740991"),
                ("Mcp-Param-Dry-Run", "false"),
                ("Mcp-Param-Limit", "2"),
                ("Mcp-Param-Region", "us-west1"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        assert_eq!(some, [("Mcp-Param-Region".to_owned(), String::new())]);
    }

    #[test]
    fn arguments_must_match_their_type() {
        let schema = json!({
            "properties": {
                "flag": { "type": "boolean", "x-mcp-header": "Flag" },
                "count": { "type": "integer", "x-mcp-header": "Count" },
            },
        });

        let cases = [
            (
                json!({ "flag": "true" }),
                "Argument flag must be a boolean.",
            ),
            (
                json!({ "count": 9_007_199_254_740_992_i64 }),
                "Argument count must be an integer from -(2^53 - 1) to 2^53 - 1.",
            ),
            (
                json!({ "count": 1.5 }),
                "Argument count must be an integer from -(2^53 - 1) to 2^53 - 1.",
            ),
        ];
        for (arguments, message) in cases {
            let error = send(&schema, &arguments).unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn annotations_must_be_valid() {
        let property = |annotated: Value| json!({ "properties": { "a": annotated } });
        let cases = [
            (
                json!({ "type": "string", "x-mcp-header": "Region" }),
                "x-mcp-header may only annotate properties reached through properties alone",
            ),
            (
                json!({ "items": { "type": "string", "x-mcp-header": "Item" } }),
                "x-mcp-header may only annotate properties reached through properties alone",
            ),
            (
                json!({
                    "properties": {
                        "a": { "anyOf": [{ "type": "string", "x-mcp-header": "A" }] },
                    },
                }),
                "x-mcp-header may only annotate properties reached through properties alone",
            ),
            (
                json!({
                    "$defs": {
                        "a": {
                            "properties": { "b": { "type": "string", "x-mcp-header": "B" } },
                        },
                    },
                }),
                "x-mcp-header may only annotate properties reached through properties alone",
            ),
            (
                property(json!({ "type": "number", "x-mcp-header": "A" })),
                "x-mcp-header of a needs a string, boolean or integer type",
            ),
            (
                property(json!({ "x-mcp-header": "A" })),
                "x-mcp-header of a needs a string, boolean or integer type",
            ),
            (
                property(json!({ "type": ["string", "integer"], "x-mcp-header": "A" })),
                "x-mcp-header of a needs a string, boolean or integer type",
            ),
            (
                property(json!({ "type": "string", "x-mcp-header": "A B" })),
                "x-mcp-header of a is not a header name",
            ),
            (
                property(json!({ "type": "string", "x-mcp-header": "" })),
                "x-mcp-header of a is not a header name",
            ),
            (
                json!({
                    "properties": {
                        "a": { "type": "string", "x-mcp-header": "Name" },
                        "b": { "type": "string", "x-mcp-header": "NAME" },
                    },
                }),
                "x-mcp-header NAME is used more than once",
            ),
        ];

        for (schema, message) in cases {
            let error = mirrored(&schema).unwrap_err();
            assert_eq!(error.to_string(), message, "{schema}");
        }
    }

    #[test]
    fn annotations_are_only_read_from_schemas() {
        let schema = json!({
            "properties": {
                "x-mcp-header": { "type": "string" },
                "a": {
                    "type": "string",
                    "default": { "x-mcp-header": "Default" },
                    "const": { "x-mcp-header": "Const" },
                },
            },
            "dependentRequired": { "x-mcp-header": ["a"] },
            "examples": [{ "x-mcp-header": "Example" }],
            "x-vendor": { "x-mcp-header": "Vendor" },
        });

        assert_eq!(mirrored(&schema).unwrap(), []);
    }

    #[test]
    fn values_unsafe_for_headers_are_base64_encoded() {
        let cases = [
            ("us-west1", "us-west1"),
            ("a\tb c", "a\tb c"),
            ("", ""),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("tab\t", "=?base64?dGFiCQ==?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("delete\u{7f}", "=?base64?ZGVsZXRlfw==?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
            ("=?BASE64?literal?=", "=?BASE64?literal?="),
            ("=?base64?literal", "=?base64?literal"),
        ];

        for (text, encoded) in cases {
            assert_eq!(encode(text), encoded, "{text:?}");
        }
    }
}
