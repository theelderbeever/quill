//! ClickHouse parameters: server-side `{name:Type}` and client-side `?`.
use quill_core::{
    error::Result,
    query::{ParameterKey, ParameterSpec},
};

use crate::param::{self, Param};

/// Bind a `?` as the literal `param`'s native type calls for: a number, a
/// boolean, NULL, or otherwise an escaped string the server converts.
pub(super) fn bind(
    query: clickhouse::query::Query,
    param: &Param<'_>,
) -> Result<clickhouse::query::Query> {
    if param.text().is_none() {
        return Ok(query.bind(Option::<&str>::None));
    }
    let ty = param.native_type().map(unwrapped).unwrap_or_default();
    Ok(match ty {
        "Int8" | "Int16" | "Int32" | "Int64" => query.bind(param.parse::<i64>()?),
        "Int128" | "Int256" => query.bind(param.parse::<i128>()?),
        "UInt8" | "UInt16" | "UInt32" | "UInt64" => query.bind(param.parse::<u64>()?),
        "UInt128" | "UInt256" => query.bind(param.parse::<u128>()?),
        "Float32" | "Float64" => query.bind(param.parse::<f64>()?),
        "Bool" | "Boolean" => query.bind(param.map(param::boolean)?),
        _ => query.bind(param.text()),
    })
}

/// `Nullable(T)` and `LowCardinality(T)` bind as `T`.
fn unwrapped(ty: &str) -> &str {
    let mut ty = ty.trim();
    while let Some(inner) = ["Nullable(", "LowCardinality("]
        .iter()
        .find_map(|w| ty.strip_prefix(w).and_then(|t| t.strip_suffix(')')))
    {
        ty = inner.trim();
    }
    ty
}

/// Every `{name:Type}` in `sql`, in order of first appearance. Reads only;
/// skips string literals, quoted identifiers and comments.
pub(super) fn describe(sql: &str) -> Vec<ParameterSpec> {
    let mut specs: Vec<ParameterSpec> = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"' | b'`') => i = skip_quoted(bytes, i, quote),
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = memchr(bytes, i, b'\n');
            }
            b'#' => i = memchr(bytes, i, b'\n'),
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| i + 2 + end + 2);
            }
            b'{' => {
                let end = memchr(bytes, i, b'}');
                if let Some(spec) = sql.get(i + 1..end).and_then(spec)
                    && !specs.iter().any(|s| s.key == spec.key)
                {
                    specs.push(spec);
                }
                i = end + 1;
            }
            _ => i += 1,
        }
    }
    specs
}

/// The index of the next `byte` after `from`, or the end.
fn memchr(bytes: &[u8], from: usize, byte: u8) -> usize {
    bytes[from..]
        .iter()
        .position(|b| *b == byte)
        .map_or(bytes.len(), |p| from + p)
}

/// The index after the quote closing the one at `start`. Handles `\`
/// escapes and doubled quotes.
fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote && bytes.get(i + 1) == Some(&quote) => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn spec(inner: &str) -> Option<ParameterSpec> {
    let (name, ty) = inner.split_once(':')?;
    let (name, ty) = (name.trim(), ty.trim());
    let identifier =
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (identifier && !ty.is_empty()).then(|| ParameterSpec {
        key: ParameterKey::Name(name.to_owned()),
        native_type: Some(ty.to_owned()),
        label: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(sql: &str) -> Vec<(String, String)> {
        describe(sql)
            .into_iter()
            .map(|s| {
                let ParameterKey::Name(name) = s.key else {
                    unreachable!("ClickHouse specs are named")
                };
                (name, s.native_type.unwrap_or_default())
            })
            .collect()
    }

    #[test]
    fn extracts_names_and_nested_types_once() {
        let sql = "SELECT {id:UInt64}, { m : Map(String, UInt8) }, {id:UInt64}, \
                   {at:Nullable(DateTime64(3))}";
        assert_eq!(
            names(sql),
            vec![
                ("id".into(), "UInt64".into()),
                ("m".into(), "Map(String, UInt8)".into()),
                ("at".into(), "Nullable(DateTime64(3))".into()),
            ]
        );
    }

    #[test]
    fn skips_literals_and_comments() {
        let sql = "SELECT '{a:Int8}', 'it''s {b:Int8}', `{c:Int8}` -- {d:Int8}\n\
                   /* {e:Int8} */ # {f:Int8}\n, {g:String}";
        assert_eq!(names(sql), vec![("g".into(), "String".into())]);
    }

    #[test]
    fn ignores_braces_that_are_not_parameters() {
        assert!(names("SELECT {}, {x}, {:Int8}, {a b:Int8}").is_empty());
    }

    #[test]
    fn unwraps_nullable_and_low_cardinality() {
        assert_eq!(unwrapped("Nullable(Int64)"), "Int64");
        assert_eq!(unwrapped("LowCardinality(Nullable(String))"), "String");
        assert_eq!(unwrapped("Array(Int64)"), "Array(Int64)");
    }
}
