//! Argument checks. Messages follow dsh's `invalid arguments: …`. A `null`
//! counts as omitted, because some providers send it for optional properties.

use serde_json::{Map, Value};

use crate::Failure;

pub(crate) struct Args<'a>(Option<&'a Map<String, Value>>);

pub(crate) fn invalid(violation: impl std::fmt::Display) -> Failure {
    format!("invalid arguments: {violation}")
}

impl<'a> Args<'a> {
    pub fn new(value: &'a Value) -> Result<Self, Failure> {
        match value {
            Value::Object(map) => Ok(Args(Some(map))),
            Value::Null => Ok(Args(None)),
            _ => Err(invalid("expected a JSON object")),
        }
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        self.0
            .and_then(|map| map.get(name))
            .filter(|value| !value.is_null())
    }

    pub fn optional_str(&self, name: &str) -> Result<Option<&'a str>, Failure> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(invalid(format!("{name} must be a string"))),
        }
    }

    /// A string that must be present; it may be empty.
    pub fn str(&self, name: &str) -> Result<&'a str, Failure> {
        self.optional_str(name)?
            .ok_or_else(|| invalid(format!("{name} is required")))
    }

    /// A string that must be present and not blank.
    pub fn non_blank(&self, name: &str) -> Result<&'a str, Failure> {
        let text = self.str(name)?;
        if text.trim().is_empty() {
            return Err(invalid(format!("{name} must be a non-empty string")));
        }
        Ok(text)
    }

    /// An optional path argument: absent is fine, blank is a mistake.
    pub fn optional_path(&self, name: &str) -> Result<Option<&'a str>, Failure> {
        match self.optional_str(name)? {
            Some(text) if text.trim().is_empty() => Err(invalid(format!(
                "{name} must be a non-empty string when given"
            ))),
            other => Ok(other),
        }
    }

    pub fn optional_bool(&self, name: &str) -> Result<Option<bool>, Failure> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::Bool(flag)) => Ok(Some(*flag)),
            Some(_) => Err(invalid(format!("{name} must be a boolean"))),
        }
    }

    /// A whole number of at least 1. `2.0` counts: JSON has one number type.
    pub fn optional_positive_integer(&self, name: &str) -> Result<Option<u64>, Failure> {
        let Some(value) = self.get(name) else {
            return Ok(None);
        };
        let number = value
            .as_f64()
            .ok_or_else(|| invalid(format!("{name} must be a number")))?;
        if number < 1.0 || number.fract() != 0.0 || number > u32::MAX as f64 {
            return Err(invalid(format!("{name} must be a positive integer")));
        }
        Ok(Some(number as u64))
    }

    pub fn optional_positive_number(&self, name: &str) -> Result<Option<f64>, Failure> {
        let Some(value) = self.get(name) else {
            return Ok(None);
        };
        match value.as_f64() {
            Some(number) if number.is_finite() && number > 0.0 => Ok(Some(number)),
            _ => Err(invalid(format!(
                "invalid {name}: expected a positive number, got {value}"
            ))),
        }
    }
}
