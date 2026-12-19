//! Text-to-value conversion shared by every provider's parameter binding.
use std::str::FromStr;

use bigdecimal::BigDecimal;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};
use quill_core::{
    error::{BoxError, Error, Result},
    query::{ParameterInput, ParameterKey},
};

/// One parameter under conversion, kept whole for error context.
pub(crate) struct Param<'a> {
    pub key: ParameterKey,
    pub input: &'a ParameterInput,
}

impl<'a> Param<'a> {
    pub fn new(key: ParameterKey, input: &'a ParameterInput) -> Self {
        Self { key, input }
    }

    /// Every positional input with its key, in binding order.
    pub fn positional(inputs: &'a [ParameterInput]) -> impl Iterator<Item = Self> + 'a {
        inputs
            .iter()
            .enumerate()
            .map(|(i, input)| Self::new(ParameterKey::nth(i), input))
    }

    pub fn native_type(&self) -> Option<&'a str> {
        self.input.native_type()
    }

    pub fn text(&self) -> Option<&'a str> {
        self.input.text.as_deref()
    }

    /// Convert the text with `f`; `None` is NULL.
    pub fn map<T, E: Into<BoxError>>(
        &self,
        f: impl FnOnce(&'a str) -> Result<T, E>,
    ) -> Result<Option<T>> {
        self.text()
            .map(|text| f(text).map_err(|e| self.invalid(e.into())))
            .transpose()
    }

    pub fn parse<T: FromStr>(&self) -> Result<Option<T>>
    where
        T::Err: Into<BoxError>,
    {
        self.map(parsed::<T>)
    }

    pub fn owned(&self) -> Option<String> {
        self.input.text.clone()
    }

    fn invalid(&self, source: BoxError) -> Error {
        Error::Parameter {
            key: self.key.clone(),
            native_type: self.native_type().unwrap_or("text").to_owned(),
            text: self.text().unwrap_or_default().to_owned(),
            source,
        }
    }
}

/// A type name lowercased with any `(…)` modifier dropped: `VARCHAR(20)` is
/// `varchar`, `numeric(10, 2)` is `numeric`.
pub(crate) fn base_type(name: &str) -> String {
    let base = name.split_once('(').map_or(name, |(base, _)| base);
    base.trim().to_lowercase()
}

/// `true`, `t`, `yes`, `y`, `on`, `1` and their negations, in any case.
pub(crate) fn boolean(text: &str) -> Result<bool, BoxError> {
    match text.trim().to_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "on" | "1" => Ok(true),
        "false" | "f" | "no" | "n" | "off" | "0" => Ok(false),
        _ => Err("expected true or false".into()),
    }
}

/// Binary values are `\x`- or `0x`-prefixed hex.
pub(crate) fn hex(text: &str) -> Result<Vec<u8>, BoxError> {
    let text = text.trim();
    let digits = text
        .strip_prefix("\\x")
        .or_else(|| text.strip_prefix("0x"))
        .ok_or(r"expected \x-prefixed hex")?;
    if digits.len() % 2 != 0 {
        return Err("hex has an odd number of digits".into());
    }
    digits
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair)?;
            Ok(u8::from_str_radix(pair, 16)?)
        })
        .collect()
}

/// Any [`FromStr`] type, as a plain conversion function.
pub(crate) fn parsed<T: FromStr>(text: &str) -> Result<T, BoxError>
where
    T::Err: Into<BoxError>,
{
    text.trim().parse::<T>().map_err(Into::into)
}

pub(crate) fn decimal(text: &str) -> Result<BigDecimal, BoxError> {
    Ok(BigDecimal::from_str(text.trim())?)
}

pub(crate) fn date(text: &str) -> Result<NaiveDate, BoxError> {
    Ok(text.trim().parse()?)
}

pub(crate) fn time(text: &str) -> Result<NaiveTime, BoxError> {
    Ok(text.trim().parse()?)
}

/// `2024-01-02 03:04:05[.fff]`, with a space or `T`.
pub(crate) fn timestamp(text: &str) -> Result<NaiveDateTime, BoxError> {
    let text = text.trim();
    Ok(NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").or_else(|_| text.parse())?)
}

/// A timestamp with an offset, e.g. `2024-01-02 03:04:05+00` or RFC 3339.
pub(crate) fn timestamptz(text: &str) -> Result<DateTime<FixedOffset>, BoxError> {
    let text = text.trim();
    Ok(DateTime::parse_from_rfc3339(text)
        .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f%#z"))
        .or_else(|_| text.parse())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_requires_prefix_and_even_digits() {
        assert_eq!(hex(r"\x00ff").ok(), Some(vec![0, 255]));
        assert_eq!(hex("0xAB").ok(), Some(vec![0xab]));
        assert!(hex("00ff").is_err());
        assert!(hex(r"\x0").is_err());
        assert!(hex(r"\xzz").is_err());
    }

    #[test]
    fn base_type_drops_modifiers() {
        assert_eq!(base_type("VARCHAR(20)"), "varchar");
        assert_eq!(base_type(" numeric(10, 2) "), "numeric");
        assert_eq!(base_type("bigint unsigned"), "bigint unsigned");
    }

    #[test]
    fn timestamps_accept_space_or_t() {
        assert!(timestamp("2024-01-02 03:04:05").is_ok());
        assert!(timestamp("2024-01-02T03:04:05.123").is_ok());
        assert!(timestamptz("2024-01-02 03:04:05+00").is_ok());
        assert!(timestamptz("2024-01-02T03:04:05Z").is_ok());
        assert!(timestamptz("2024-01-02").is_err());
    }

    #[test]
    fn conversion_error_names_key_type_and_text() {
        let input = ParameterInput::new(Some("int8"), Some("abc"));
        let error = Param::new(ParameterKey::nth(1), &input)
            .parse::<i64>()
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            Some("parameter #2: `abc` is not a valid int8")
        );
    }

    #[test]
    fn null_text_is_none() -> Result<()> {
        let input = ParameterInput::null(Some("int8"));
        assert_eq!(
            Param::new(ParameterKey::nth(0), &input).parse::<i64>()?,
            None
        );
        Ok(())
    }
}
