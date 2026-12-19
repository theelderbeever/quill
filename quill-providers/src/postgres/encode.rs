//! Parameter text to Postgres values, by the same kinds [`super::decode`] reads.
use quill_core::error::{BoxError, Result};
use sqlx::{
    Postgres,
    postgres::{PgArguments, types::Oid},
    query::Query,
    types::{JsonValue, uuid::Uuid},
};

use super::decode::{Kind, Scalar};
use crate::param::{self, Param};

type PgQuery = Query<'static, Postgres, PgArguments>;

/// Bind `param` typed by its native type. Untyped and unknown types bind as
/// text; the statement casts them (`$1::inet`) as it would for text from code.
pub(super) fn bind(query: PgQuery, param: &Param<'_>) -> Result<PgQuery> {
    let kind = param
        .native_type()
        .map_or(Kind::Scalar(Scalar::Text), Kind::parse);
    macro_rules! list {
        ($f:expr) => {
            query.bind(param.map(|text| {
                elements(text)?
                    .into_iter()
                    .map(|e| e.as_deref().map($f).transpose())
                    .collect::<Result<Vec<_>, BoxError>>()
            })?)
        };
    }
    Ok(match kind {
        Kind::Scalar(scalar) => match scalar {
            Scalar::Bool => query.bind(param.map(param::boolean)?),
            Scalar::Int2 => query.bind(param.parse::<i16>()?),
            Scalar::Int4 => query.bind(param.parse::<i32>()?),
            Scalar::Int8 => query.bind(param.parse::<i64>()?),
            Scalar::Oid => query.bind(param.parse::<u32>()?.map(Oid)),
            Scalar::Float4 => query.bind(param.parse::<f32>()?),
            Scalar::Float8 => query.bind(param.parse::<f64>()?),
            Scalar::Numeric => query.bind(param.map(param::decimal)?),
            Scalar::Bytea => query.bind(param.map(param::hex)?),
            Scalar::Date => query.bind(param.map(param::date)?),
            Scalar::Time => query.bind(param.map(param::time)?),
            Scalar::Timestamp => query.bind(param.map(param::timestamp)?),
            Scalar::TimestampTz => query.bind(param.map(param::timestamptz)?),
            Scalar::Uuid => query.bind(param.parse::<Uuid>()?),
            Scalar::Json => query.bind(param.parse::<JsonValue>()?),
            Scalar::Text | Scalar::Void | Scalar::Other => query.bind(param.owned()),
        },
        Kind::Array(element) => match element {
            Scalar::Bool => list!(param::boolean),
            Scalar::Int2 => list!(param::parsed::<i16>),
            Scalar::Int4 => list!(param::parsed::<i32>),
            Scalar::Int8 => list!(param::parsed::<i64>),
            Scalar::Float4 => list!(param::parsed::<f32>),
            Scalar::Float8 => list!(param::parsed::<f64>),
            Scalar::Numeric => list!(param::decimal),
            Scalar::Text => list!(|s: &str| Ok::<_, BoxError>(s.to_owned())),
            Scalar::Bytea => list!(param::hex),
            Scalar::Date => list!(param::date),
            Scalar::Time => list!(param::time),
            Scalar::Timestamp => list!(param::timestamp),
            Scalar::TimestampTz => list!(param::timestamptz),
            Scalar::Uuid => list!(param::parsed::<Uuid>),
            Scalar::Json => list!(param::parsed::<JsonValue>),
            Scalar::Oid | Scalar::Void | Scalar::Other => query.bind(param.owned()),
        },
    })
}

/// Elements of a one-dimensional array literal: `{1,"a b",NULL}`. Quoted
/// elements may escape `"` and `\` with `\`; an unquoted `NULL` is NULL.
fn elements(text: &str) -> Result<Vec<Option<String>>, BoxError> {
    let inner = text
        .trim()
        .strip_prefix('{')
        .and_then(|t| t.strip_suffix('}'))
        .ok_or("expected an array literal such as {1,2,3}")?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut item = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_quotes => item.push(chars.next().ok_or("dangling escape")?),
            '"' => {
                if !in_quotes && !quoted {
                    // Whitespace before an opening quote is not content.
                    item.clear();
                }
                in_quotes = !in_quotes;
                quoted = true;
            }
            c if quoted && !in_quotes && c.is_whitespace() => {}
            '{' | '}' if !in_quotes => return Err("nested arrays are not supported".into()),
            ',' if !in_quotes => {
                out.push(element(&item, quoted));
                item.clear();
                quoted = false;
            }
            c => item.push(c),
        }
    }
    if in_quotes {
        return Err("unterminated quote".into());
    }
    out.push(element(&item, quoted));
    Ok(out)
}

fn element(item: &str, quoted: bool) -> Option<String> {
    if quoted {
        return Some(item.to_owned());
    }
    let item = item.trim();
    (!item.eq_ignore_ascii_case("null")).then(|| item.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_literals_split_quote_and_null() {
        let parsed = elements(r#"{1, "a,b", NULL, "NULL", "q\"x"}"#).ok();
        assert_eq!(
            parsed,
            Some(vec![
                Some("1".into()),
                Some("a,b".into()),
                None,
                Some("NULL".into()),
                Some("q\"x".into()),
            ])
        );
        assert_eq!(elements("{}").ok(), Some(Vec::new()));
        assert!(elements("1,2").is_err());
        assert!(elements("{{1},{2}}").is_err());
        assert!(elements(r#"{"open}"#).is_err());
    }

    #[test]
    fn kinds_accept_sql_and_driver_spellings() {
        assert_eq!(Kind::parse("bigint"), Kind::Scalar(Scalar::Int8));
        assert_eq!(Kind::parse("INT8"), Kind::Scalar(Scalar::Int8));
        assert_eq!(Kind::parse("varchar(20)"), Kind::Scalar(Scalar::Text));
        assert_eq!(Kind::parse("integer[]"), Kind::Array(Scalar::Int4));
        assert_eq!(Kind::parse("_uuid"), Kind::Array(Scalar::Uuid));
        assert_eq!(
            Kind::parse("timestamp(3) with time zone"),
            Kind::Scalar(Scalar::TimestampTz)
        );
        assert_eq!(Kind::parse("jsonb"), Kind::Scalar(Scalar::Json));
        assert_eq!(Kind::parse("inet"), Kind::Scalar(Scalar::Other));
    }
}
