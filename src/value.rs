use serde_json::{Map, Value};

const MAX_SAFE_INTEGER: f64 = ((1_u64 << 53) - 1) as f64;

/// Native types supported by typed flag lookups: `bool`, `i64`, `f64`, `&str`,
/// and `&serde_json::Map<String, serde_json::Value>`.
///
/// Numeric lookups use flagd's strict numeric range: `±(2^53 − 1)`. Use a
/// raw resolution to inspect the JSON value after flagd's numeric normalization.
pub trait FlagValue<'a>: sealed::Sealed + Copy {
    #[doc(hidden)]
    const NAME: &'static str;

    #[doc(hidden)]
    fn read(value: &'a Value) -> Option<Self>;
}

mod sealed {
    pub trait Sealed {}

    impl Sealed for bool {}
    impl Sealed for i64 {}
    impl Sealed for f64 {}
    impl Sealed for &str {}
    impl Sealed for &serde_json::Map<String, serde_json::Value> {}
}

impl FlagValue<'_> for bool {
    const NAME: &'static str = "boolean";

    fn read(value: &Value) -> Option<Self> {
        value.as_bool()
    }
}

impl FlagValue<'_> for i64 {
    const NAME: &'static str = "integer";

    fn read(value: &Value) -> Option<Self> {
        let number = f64::read(value)?;
        (number.fract() == 0.0).then_some(number as i64)
    }
}

impl FlagValue<'_> for f64 {
    const NAME: &'static str = "float";

    fn read(value: &Value) -> Option<Self> {
        let number = value.as_f64()?;
        (number.abs() <= MAX_SAFE_INTEGER).then_some(number)
    }
}

pub(crate) fn normalize_large_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if let Some(float) = number.as_f64()
                && float.abs() > MAX_SAFE_INTEGER
                && let Some(encoded) = go_json_number(float)
            {
                // Keep the same decimal number Go exposes after its float64
                // round trip, even when the original JSON integer was exact.
                *number = encoded
                    .parse()
                    .expect("finite float formats as a JSON number");
            }
        }
        Value::Array(values) => values.iter_mut().for_each(normalize_large_numbers),
        Value::Object(values) => values.values_mut().for_each(normalize_large_numbers),
        _ => {}
    }
}

pub(crate) fn go_json_number(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    if value != 0.0 && !(1e-6..1e21).contains(&value.abs()) {
        let scientific = format!("{value:e}");
        let (mantissa, exponent) = scientific.split_once('e').expect("scientific notation");
        let sign = if exponent.starts_with('-') { "" } else { "+" };
        Some(format!("{mantissa}e{sign}{exponent}"))
    } else {
        Some(value.to_string())
    }
}

impl<'a> FlagValue<'a> for &'a str {
    const NAME: &'static str = "string";

    fn read(value: &'a Value) -> Option<Self> {
        value.as_str()
    }
}

impl<'a> FlagValue<'a> for &'a Map<String, Value> {
    const NAME: &'static str = "object";

    fn read(value: &'a Value) -> Option<Self> {
        value.as_object()
    }
}
