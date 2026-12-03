use ciborium::Value as Cbor;
use datalogic_rs::{
    ArenaExt, CustomOperator, DataValue, EvalInput, bumpalo::Bump, operator::EvalContext,
};
use semver::{Prerelease, Version};
use serde_json::{Number, Value};

use super::{RESULTS, Selection, identity, is_selection};
use crate::value::go_json_number;
use crate::{Metadata, Reason};

pub(super) enum StringComparison {
    StartsWith,
    EndsWith,
}

fn arguments<'a>(args: &[&'a DataValue<'a>]) -> Option<&'a [DataValue<'a>]> {
    match args {
        [DataValue::Array(items)] => Some(items),
        _ => None,
    }
}

impl CustomOperator for StringComparison {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let Some([text, pattern]) = arguments(args) else {
            return Ok(arena.null());
        };
        let (Some(text), Some(pattern)) = (text.as_str(), pattern.as_str()) else {
            return Ok(arena.null());
        };
        Ok(arena.bool(match self {
            Self::StartsWith => text.starts_with(pattern),
            Self::EndsWith => text.ends_with(pattern),
        }))
    }
}

pub(super) struct Semver;

impl CustomOperator for Semver {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let Some([left, operator, right]) = arguments(args) else {
            return Ok(arena.null());
        };
        let (Some(left), Some(right)) = (version(left), version(right)) else {
            return Ok(arena.null());
        };
        let order = left.precedence(&right);
        Ok(arena.bool(match operator.as_str() {
            Some("=") => order.is_eq(),
            Some("!=") => order.is_ne(),
            Some("<") => order.is_lt(),
            Some("<=") => order.is_le(),
            Some(">") => order.is_gt(),
            Some(">=") => order.is_ge(),
            Some("^") => left.core[0] == right.core[0],
            Some("~") => left.core[..2] == right.core[..2],
            _ => return Ok(arena.null()),
        }))
    }
}

struct SemanticVersion {
    core: [String; 3],
    prerelease: Prerelease,
}

impl SemanticVersion {
    fn precedence(&self, other: &Self) -> Ordering {
        self.core
            .iter()
            .zip(&other.core)
            .find_map(|(left, right)| {
                let order = left.len().cmp(&right.len()).then_with(|| left.cmp(right));
                order.ne(&Ordering::Equal).then_some(order)
            })
            .unwrap_or_else(|| self.prerelease.cmp(&other.prerelease))
    }
}

fn version(value: &DataValue<'_>) -> Option<SemanticVersion> {
    let text = value.as_str()?;
    let suffix_start = text.find(['-', '+']).unwrap_or(text.len());
    let (core, suffix) = text.split_at(suffix_start);
    let mut core_parts = core.split('.');
    let mut numbers = ["0"; 3];
    for number in &mut numbers {
        match core_parts.next() {
            Some(part)
                if !part.is_empty()
                    && part.bytes().all(|byte| byte.is_ascii_digit())
                    && (part.len() == 1 || !part.starts_with('0')) =>
            {
                *number = part
            }
            _ => return None,
        }
    }
    if core_parts.next().is_some() {
        return None;
    }
    // Go permits version components larger than u64. Validate the shared
    // suffix grammar with semver, keeping exact digits for core comparison.
    let suffix = Version::parse(&format!("0.0.0{suffix}")).ok()?;
    Some(SemanticVersion {
        core: numbers.map(str::to_owned),
        prerelease: suffix.pre,
    })
}

pub(super) struct Fractional;

impl CustomOperator for Fractional {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [DataValue::Array(buckets), input] = args else {
            return Ok(arena.null());
        };
        if !input.is_object() {
            return Ok(arena.null());
        }
        Ok(select_bucket(buckets, input).unwrap_or_else(|| arena.null()))
    }
}

fn select_bucket<'a>(
    args: &'a [DataValue<'a>],
    input: &DataValue<'a>,
) -> Option<&'a DataValue<'a>> {
    let (seed, buckets) = match args.split_first()? {
        (DataValue::Null, _) => return None,
        (DataValue::Array(_), _) => {
            let key = input.get("targetingKey")?.as_str()?;
            if key.is_empty() {
                return None;
            }
            let flag = input
                .get("$flagd")
                .and_then(|env| env.get("flagKey"))
                .and_then(DataValue::as_str)
                .unwrap_or("");
            (
                Cbor::Array(vec![Cbor::Text(flag.into()), Cbor::Text(key.into())]),
                args,
            )
        }
        (seed, buckets) => (cbor(seed)?, buckets),
    };
    let mut bytes = Vec::new();
    ciborium::into_writer(&seed, &mut bytes).ok()?;
    let mut total = 0_u64;
    let mut ranges = Vec::with_capacity(buckets.len());
    for bucket in buckets {
        let DataValue::Array(items) = bucket else {
            return None;
        };
        let (variant, rest) = items.split_first()?;
        if (variant.is_array() || variant.is_object()) && !is_selection(variant) {
            return None;
        }
        let weight = match rest.first() {
            None | Some(DataValue::Null) => 1,
            Some(value) => {
                let weight = value.as_f64()?;
                if weight.fract() != 0.0 || weight > f64::from(i32::MAX) {
                    return None;
                }
                weight.max(0.0) as u64
            }
        };
        total += weight;
        if total > i32::MAX as u64 {
            return None;
        }
        ranges.push((total, variant));
    }
    let hash = murmur3::murmur3_32(&mut bytes.as_slice(), 0).ok()?;
    let bucket = (u64::from(hash) * total) >> 32;
    ranges
        .into_iter()
        .find(|(end, _)| bucket < *end)
        .map(|(_, value)| value)
}

// Go's canonical CBOR profile sorts text keys by encoded length, then bytes.
fn cbor(value: &DataValue<'_>) -> Option<Cbor> {
    Some(match value {
        DataValue::Null => Cbor::Null,
        DataValue::Bool(value) => Cbor::Bool(*value),
        DataValue::String(value) => Cbor::Text((*value).into()),
        DataValue::Number(number) => {
            let number = number.as_f64();
            if number.fract() != 0.0 {
                Cbor::Float(number)
            } else if (0.0..2_f64.powi(64)).contains(&number) {
                Cbor::Integer((number as u64).into())
            } else if (i64::MIN as f64..0.0).contains(&number) {
                Cbor::Integer((number as i64).into())
            } else {
                Cbor::Float(number)
            }
        }
        DataValue::Array(items) => Cbor::Array(items.iter().map(cbor).collect::<Option<_>>()?),
        DataValue::Object(entries) => {
            let mut entries = entries
                .iter()
                .map(|(key, value)| Some((Cbor::Text((*key).into()), cbor(value)?)))
                .collect::<Option<Vec<_>>>()?;
            entries.sort_by(|(left, _), (right, _)| {
                let left = left.as_text().expect("map keys are text");
                let right = right.as_text().expect("map keys are text");
                left.len().cmp(&right.len()).then_with(|| left.cmp(right))
            });
            Cbor::Map(entries)
        }
        // Downstream crates can enable DataLogic's non-JSON value types.
        #[allow(unreachable_patterns)]
        _ => return None,
    })
}

pub(super) struct Resolve;

impl CustomOperator for Resolve {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let Some(selection) = arguments(args).and_then(selection) else {
            return Ok(arena.null());
        };
        // A Go resolve result is false in a JSON Logic condition. Give the
        // token that same truthiness without using a shared empty singleton.
        let storage = arena.alloc([DataValue::Null]);
        let token = arena.alloc(DataValue::Array(&storage[..0]));
        let id = identity(token).expect("resolve tokens are empty arrays");
        RESULTS.with(|results| results.borrow_mut().insert(id, selection));
        Ok(token)
    }
}

fn selection(args: &[DataValue<'_>]) -> Option<Selection> {
    if !(1..=3).contains(&args.len()) {
        return None;
    }
    let variant = match &args[0] {
        DataValue::Null => None,
        value => Some(variant_key(value)?),
    };
    let reason = match args.get(1) {
        None | Some(DataValue::Null) => None,
        Some(value) => Some(Reason::Custom(value.as_str()?.into())),
    };
    let mut metadata = Metadata::new();
    match args.get(2) {
        None | Some(DataValue::Null) => {}
        Some(DataValue::Array(pairs)) => {
            for pair in *pairs {
                let DataValue::Array([key, value]) = pair else {
                    return None;
                };
                let key = key.as_str()?;
                let value = match value {
                    DataValue::Bool(value) => Value::Bool(*value),
                    DataValue::String(value) => Value::String((*value).into()),
                    DataValue::Number(value) => Value::Number(Number::from_f64(value.as_f64())?),
                    _ => return None,
                };
                if !matches!(key, "flagSetId" | "version") {
                    metadata.insert(key.into(), value);
                }
            }
        }
        _ => return None,
    }
    Some(Selection {
        explicit_resolve: true,
        variant,
        reason,
        metadata,
    })
}

pub(super) enum Arithmetic {
    Abs,
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Max,
    Min,
}

impl Arithmetic {
    pub(super) const OPERATORS: [(&str, &str, Self); 8] = [
        ("abs", "flagd:abs", Self::Abs),
        ("+", "flagd:+", Self::Add),
        ("-", "flagd:-", Self::Subtract),
        ("*", "flagd:*", Self::Multiply),
        ("/", "flagd:/", Self::Divide),
        ("%", "flagd:%", Self::Modulo),
        ("max", "flagd:max", Self::Max),
        ("min", "flagd:min", Self::Min),
    ];
}

impl CustomOperator for Arithmetic {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [argument] = args else {
            unreachable!("numeric operators have one wrapped argument");
        };
        let items = arguments(args).unwrap_or(&[]);
        let operands = items.split_first();
        let number = match self {
            Self::Abs => match argument {
                DataValue::Array([]) => 0.0,
                DataValue::Array(items) => numeric_operand(&items[0])?.abs(),
                value => numeric_operand(value)?.abs(),
            },
            Self::Add if !argument.is_array() => numeric_operand(argument)?,
            Self::Add => items.iter().try_fold(0.0, |sum, item| {
                numeric_operand(item).map(|value| sum + value)
            })?,
            Self::Multiply => items.iter().try_fold(1.0, |product, item| {
                numeric_operand(item).map(|value| product * value)
            })?,
            Self::Subtract | Self::Divide => match operands {
                None => 0.0,
                Some((first, [])) if matches!(self, Self::Subtract) => -numeric_operand(first)?,
                Some((first, rest)) => rest.iter().try_fold(
                    numeric_operand(first)?,
                    |total, item| -> datalogic_rs::Result<f64> {
                        let value = numeric_operand(item)?;
                        Ok(if matches!(self, Self::Divide) {
                            total / value
                        } else {
                            total - value
                        })
                    },
                )?,
            },
            Self::Modulo => {
                let [left, right, ..] = items else {
                    return Err(datalogic_rs::Error::type_error(
                        "modulo requires two arguments",
                    ));
                };
                numeric_operand(left)? % numeric_operand(right)?
            }
            Self::Max | Self::Min => {
                let Some((first, rest)) = operands else {
                    return Ok(arena.null());
                };
                rest.iter().try_fold(
                    numeric_operand(first)?,
                    |current, item| -> datalogic_rs::Result<f64> {
                        let candidate = numeric_operand(item)?;
                        let replace = if matches!(self, Self::Max) {
                            candidate > current
                        } else {
                            candidate < current
                        };
                        Ok(if replace { candidate } else { current })
                    },
                )?
            }
        };
        Ok(arena.f64(number))
    }
}

fn numeric_operand(value: &DataValue<'_>) -> datalogic_rs::Result<f64> {
    match value {
        DataValue::Number(number) => Ok(number.as_f64()),
        DataValue::String(text) => Ok(text.parse().unwrap_or(0.0)),
        _ => Err(datalogic_rs::Error::type_error(
            "expected a number or numeric string",
        )),
    }
}

pub(super) fn variant_key(value: &DataValue<'_>) -> Option<String> {
    match value {
        DataValue::String(value) => Some((*value).into()),
        DataValue::Bool(value) => Some(value.to_string()),
        DataValue::Number(value) => go_json_number(value.as_f64()),
        _ => None,
    }
}

pub(super) fn plain_variant_key(value: &DataValue<'_>) -> Result<String, String> {
    if let DataValue::String(key) = value {
        return Ok((*key).to_owned());
    }
    let mut json = String::new();
    write_targeting_json(value, &mut json)?;
    Ok(json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace('"', ""))
}

fn write_targeting_json(value: &DataValue<'_>, output: &mut String) -> Result<(), String> {
    match value {
        DataValue::Number(number) => {
            let encoded = go_json_number(number.as_f64())
                .ok_or_else(|| "targeting produced a non-finite number".to_owned())?;
            output.push_str(&encoded);
        }
        DataValue::Array(_) if is_selection(value) => output.push_str("{}"),
        DataValue::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                write_targeting_json(item, output)?;
            }
            output.push(']');
        }
        DataValue::Object(entries) => {
            let mut entries: Vec<_> = entries.iter().collect();
            entries.sort_unstable_by_key(|(key, _)| *key);
            output.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                output.push_str(&DataValue::String(key).to_json_string());
                output.push(':');
                write_targeting_json(item, output)?;
            }
            output.push('}');
        }
        _ => output.push_str(&value.to_json_string()),
    }
    Ok(())
}

pub(super) struct Literal;

impl CustomOperator for Literal {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        match args {
            [DataValue::String(json)] => json.into_arena_value(arena),
            _ => unreachable!("literal operator is generated by the rule compiler"),
        }
    }
}

pub(super) struct Var;

impl CustomOperator for Var {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [argument, input, bindings @ ..] = args else {
            unreachable!("variable operator has at least two arguments")
        };
        for bound in bindings {
            let value = lookup_var(argument, bound, arena)?;
            if !value.is_null() {
                return Ok(value);
            }
        }
        lookup_var(argument, input, arena)
    }
}

pub(super) fn lookup_var<'a>(
    argument: &'a DataValue<'a>,
    input: &'a DataValue<'a>,
    arena: &'a Bump,
) -> datalogic_rs::Result<&'a DataValue<'a>> {
    let mut fallback = arena.null();
    let path = match argument {
        DataValue::Null if input.is_array() || input.is_object() => return Ok(fallback),
        DataValue::Null | DataValue::String("") | DataValue::Array([]) => return Ok(input),
        DataValue::String(path) => *path,
        DataValue::Number(number) => arena.alloc_str(&number.as_f64().to_string()),
        DataValue::Array(items) => {
            if let [_, default] = *items {
                fallback = default;
            }
            items[0]
                .as_str()
                .ok_or_else(|| datalogic_rs::Error::type_error("variable path must be a string"))?
        }
        _ => return Err(datalogic_rs::Error::type_error("invalid variable path")),
    };
    let mut value = input;
    for part in path.split('.').filter(|part| !part.is_empty()) {
        let next = if value.is_array() {
            part.parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && n.trunc() >= 0.0)
                .and_then(|n| value.get(n as usize))
        } else {
            value.get(part)
        };
        match next {
            Some(next) if !next.is_null() => value = next,
            _ => return Ok(fallback),
        }
    }
    Ok(value)
}

pub(super) struct In;

impl CustomOperator for In {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let Some((value, rest)) = arguments(args).and_then(<[_]>::split_first) else {
            return Err(datalogic_rs::Error::type_error(
                "in requires an array of arguments",
            ));
        };
        let result = match rest.first() {
            Some(DataValue::String(text)) => {
                let pattern = value
                    .as_str()
                    .ok_or_else(|| datalogic_rs::Error::type_error("substring must be a string"))?;
                text.contains(pattern)
            }
            Some(DataValue::Array(items)) => {
                for item in *items {
                    let matched = if let DataValue::Array([start, end, ..]) = item {
                        let value = numeric_operand(value)?;
                        value >= numeric_operand(start)? && value <= numeric_operand(end)?
                    } else if item.is_array() {
                        return Err(datalogic_rs::Error::type_error("range requires two bounds"));
                    } else if let DataValue::Number(number) = value {
                        number.as_f64() == numeric_operand(item)?
                    } else {
                        comparable_equal(value, item)?
                    };
                    if matched {
                        return Ok(arena.bool(true));
                    }
                }
                false
            }
            _ => false,
        };
        Ok(arena.bool(result))
    }
}

fn comparable_equal(left: &DataValue<'_>, right: &DataValue<'_>) -> datalogic_rs::Result<bool> {
    if is_selection(left) || is_selection(right) {
        return Ok(identity(left)
            .zip(identity(right))
            .is_some_and(|(a, b)| a == b));
    }
    match (left, right) {
        (DataValue::Object(_), DataValue::Object(_))
        | (DataValue::Array(_), DataValue::Array(_)) => Err(datalogic_rs::Error::type_error(
            "objects and arrays are not comparable",
        )),
        _ => Ok(left == right),
    }
}

pub(super) enum Compare {
    Equal { strict: bool, negate: bool },
    Ordered { reverse: bool, inclusive: bool },
}

impl Compare {
    pub(super) const OPERATORS: [(&str, &str, Self); 8] = [
        (
            "==",
            "flagd:==",
            Self::Equal {
                strict: false,
                negate: false,
            },
        ),
        (
            "!=",
            "flagd:!=",
            Self::Equal {
                strict: false,
                negate: true,
            },
        ),
        (
            "===",
            "flagd:===",
            Self::Equal {
                strict: true,
                negate: false,
            },
        ),
        (
            "!==",
            "flagd:!==",
            Self::Equal {
                strict: true,
                negate: true,
            },
        ),
        (
            "<",
            "flagd:<",
            Self::Ordered {
                reverse: false,
                inclusive: false,
            },
        ),
        (
            "<=",
            "flagd:<=",
            Self::Ordered {
                reverse: false,
                inclusive: true,
            },
        ),
        (
            ">",
            "flagd:>",
            Self::Ordered {
                reverse: true,
                inclusive: false,
            },
        ),
        (
            ">=",
            "flagd:>=",
            Self::Ordered {
                reverse: true,
                inclusive: true,
            },
        ),
    ];
}

impl CustomOperator for Compare {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let result = match self {
            Self::Equal { strict, negate } => {
                let equal = match arguments(args) {
                    Some([left, right, ..]) => {
                        let different_types = std::mem::discriminant(left)
                            != std::mem::discriminant(right)
                            || is_selection(left)
                            || is_selection(right);
                        (!strict || !different_types) && loosely_equal(left, right)
                    }
                    None if !strict => {
                        return Err(datalogic_rs::Error::type_error(
                            "comparison requires an argument array",
                        ));
                    }
                    _ => false,
                };
                equal != *negate
            }
            Self::Ordered { reverse, inclusive } => {
                let items = arguments(args).ok_or_else(|| {
                    datalogic_rs::Error::type_error("comparison requires an argument array")
                })?;
                let [left, right, ..] = items else {
                    return Ok(arena.bool(false));
                };
                let compare = |left: &DataValue<'_>, right: &DataValue<'_>| {
                    let (left, right) = if *reverse {
                        (right, left)
                    } else {
                        (left, right)
                    };
                    let less = match (left, right) {
                        (DataValue::String(left), DataValue::String(right)) => left < right,
                        _ => comparison_number(left) < comparison_number(right),
                    };
                    less || *inclusive && loosely_equal(left, right)
                };
                compare(left, right) && (items.len() != 3 || compare(right, &items[2]))
            }
        };
        Ok(arena.bool(result))
    }
}

fn loosely_equal(left: &DataValue<'_>, right: &DataValue<'_>) -> bool {
    match (left, right) {
        (DataValue::Null, _) | (_, DataValue::Null) => left.is_null() && right.is_null(),
        (DataValue::String(left), DataValue::String(right)) => left == right,
        _ => comparison_number(left) == comparison_number(right),
    }
}

fn comparison_number(value: &DataValue<'_>) -> f64 {
    match value {
        DataValue::Null => 0.0,
        DataValue::Number(number) => number.as_f64(),
        DataValue::Bool(value) => u8::from(*value).into(),
        DataValue::String(text) if text.trim().is_empty() => 0.0,
        DataValue::String(text) => text.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

pub(super) enum Contains {
    All,
    Any,
    None,
}

impl CustomOperator for Contains {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let Some([DataValue::Array(haystack), DataValue::Array(needles)]) = arguments(args) else {
            return Ok(arena.bool(matches!(self, Self::None)));
        };
        for needle in *needles {
            let mut present = false;
            for item in *haystack {
                if comparable_equal(item, needle)? {
                    present = true;
                    break;
                }
            }
            match (self, present) {
                (Self::All, false) | (Self::None, true) => return Ok(arena.bool(false)),
                (Self::Any, true) => return Ok(arena.bool(true)),
                _ => {}
            }
        }
        Ok(arena.bool(!matches!(self, Self::Any)))
    }
}

pub(super) struct Merge;

impl CustomOperator for Merge {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [input] = args else {
            unreachable!("merge has one wrapped argument");
        };
        if is_selection(input) {
            return Err(datalogic_rs::Error::type_error(
                "merge requires an array or scalar",
            ));
        }
        match input {
            DataValue::Bool(_) | DataValue::Number(_) | DataValue::String(_) => {
                Ok(arena.array(&[**input]))
            }
            DataValue::Array(items) => {
                let mut merged = Vec::new();
                for item in *items {
                    match item {
                        DataValue::Array(children) if !is_selection(item) => {
                            merged.extend_from_slice(children);
                        }
                        _ => merged.push(*item),
                    }
                }
                Ok(arena.array(&merged))
            }
            _ => Err(datalogic_rs::Error::type_error(
                "merge requires an array or scalar",
            )),
        }
    }
}

pub(super) struct Cat;

impl CustomOperator for Cat {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [argument] = args else {
            unreachable!("cat has one wrapped argument")
        };
        let text = match argument {
            DataValue::String(_) => return Ok(argument),
            DataValue::Array([]) => String::new(),
            DataValue::Array([value]) => string_operand(value)?,
            DataValue::Array(values) => {
                let mut text = String::new();
                for value in *values {
                    text.push_str(&string_operand(value)?);
                }
                return Ok(arena.string(text.trim()));
            }
            _ => {
                return Err(datalogic_rs::Error::type_error(
                    "cat requires a string or array",
                ));
            }
        };
        Ok(arena.string(&text))
    }
}

pub(super) struct Substr;

impl CustomOperator for Substr {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let Some([text, offset, rest @ ..]) = arguments(args) else {
            return Err(datalogic_rs::Error::type_error(
                "substr requires a value and an offset",
            ));
        };
        let text = string_operand(text)?;
        let length = text.chars().count() as i64;
        let offset = numeric_operand(offset)? as i64;
        let start = if offset < 0 { length + offset } else { offset };
        if !(0..=length).contains(&start) {
            return Ok(arena.string(&text));
        }
        let size = match rest {
            [length] => numeric_operand(length)? as i64,
            _ => length,
        };
        let end = if size < 0 {
            length + size
        } else {
            start.saturating_add(size).min(length)
        };
        if end < start {
            return Err(datalogic_rs::Error::type_error("substr end precedes start"));
        }
        let result: String = text
            .chars()
            .skip(start as usize)
            .take((end - start) as usize)
            .collect();
        Ok(arena.string(&result))
    }
}

fn string_operand(value: &DataValue<'_>) -> datalogic_rs::Result<String> {
    match value {
        DataValue::Null => Ok(String::new()),
        DataValue::String(text) => Ok((*text).into()),
        DataValue::Number(number) => Ok(number.as_f64().to_string()),
        _ => Err(datalogic_rs::Error::type_error(
            "expected a string or number",
        )),
    }
}

enum AccumulatorType {
    Bool,
    Number,
    String,
}

impl AccumulatorType {
    fn of(value: &DataValue<'_>) -> datalogic_rs::Result<Self> {
        match value {
            DataValue::Bool(_) => Ok(Self::Bool),
            DataValue::Number(_) => Ok(Self::Number),
            DataValue::String(_) => Ok(Self::String),
            _ => Err(datalogic_rs::Error::type_error(
                "reduce initial value must be a boolean, number, or string",
            )),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Number => "number",
            Self::String => "string",
        }
    }
}

pub(super) struct InvalidArguments;

impl CustomOperator for InvalidArguments {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        _: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [DataValue::String(message)] = args else {
            unreachable!("the compiler supplies an invalid-argument diagnostic");
        };
        Err(datalogic_rs::Error::type_error((*message).to_owned()))
    }
}

pub(super) struct ReduceInitial;

impl CustomOperator for ReduceInitial {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        _: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [value] = args else {
            unreachable!("reduce has one initial value")
        };
        AccumulatorType::of(value)?;
        Ok(value)
    }
}

pub(super) struct ReduceFrame;

impl CustomOperator for ReduceFrame {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [current, accumulator] = args else {
            unreachable!("reduce has current and accumulator")
        };
        Ok(arena.object(&[
            ("current", **current),
            ("accumulator", **accumulator),
            (
                "valueType",
                DataValue::String(AccumulatorType::of(accumulator)?.name()),
            ),
        ]))
    }
}

pub(super) enum ArraySource {
    Strict,
    FalsyIsEmpty,
}

impl CustomOperator for ArraySource {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        match args {
            [value @ (DataValue::Null | DataValue::Array(_))] => Ok(value),
            [value] if matches!(self, Self::FalsyIsEmpty) && !go_truthy(value) => Ok(arena.null()),
            _ => Err(datalogic_rs::Error::type_error(
                "iteration source must evaluate to an array",
            )),
        }
    }
}

pub(super) struct ReduceStep;

impl CustomOperator for ReduceStep {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [accumulator, DataValue::Array([result])] = args else {
            unreachable!("reduce has an accumulator and one body result")
        };
        Ok(match AccumulatorType::of(accumulator)? {
            AccumulatorType::Bool => arena.bool(go_truthy(result)),
            AccumulatorType::Number => arena.f64(numeric_operand(result)?),
            AccumulatorType::String => arena.string(&string_operand(result)?),
        })
    }
}

pub(super) enum Truth {
    Not,
    Bool,
}

impl CustomOperator for Truth {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [argument] = args else {
            unreachable!("truth operators have one wrapped argument");
        };
        let value = match argument {
            DataValue::Array([first, ..]) => first,
            _ => argument,
        };
        Ok(arena.bool(go_truthy(value) != matches!(self, Self::Not)))
    }
}

fn go_truthy(value: &DataValue<'_>) -> bool {
    match value {
        DataValue::Null => false,
        DataValue::Bool(value) => *value,
        DataValue::Number(number) => number.as_f64() != 0.0,
        DataValue::String(text) => !text.is_empty(),
        DataValue::Array(items) => !items.is_empty(),
        DataValue::Object(entries) => !entries.is_empty(),
        #[allow(unreachable_patterns)]
        _ => false,
    }
}

pub(super) enum Missing {
    All,
    Some,
}

impl CustomOperator for Missing {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let [argument, input] = args else {
            unreachable!("missing has arguments and context")
        };
        let (required, keys) = match (self, argument) {
            (Self::All, DataValue::String(_)) => (i64::MAX, std::slice::from_ref(*argument)),
            (Self::All, DataValue::Array(keys)) => (i64::MAX, *keys),
            (Self::Some, DataValue::Array([required, keys, ..])) => {
                let required = numeric_operand(required)? as i64;
                let DataValue::Array(keys) = keys else {
                    return Ok(arena.array(&[]));
                };
                (required, *keys)
            }
            _ => return Err(datalogic_rs::Error::type_error("invalid missing arguments")),
        };
        let mut missing = Vec::new();
        for key in keys {
            if lookup_var(key, input, arena)?.is_null() {
                missing.push(*key);
            }
        }
        let found = (keys.len() - missing.len()) as i64;
        Ok(if found < required {
            arena.array(&missing)
        } else {
            arena.array(&[])
        })
    }
}

pub(super) struct Set;

impl CustomOperator for Set {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        let Some((first, rest)) = arguments(args).and_then(<[_]>::split_first) else {
            return Ok(arena.null());
        };
        let (DataValue::Object(entries), [DataValue::String(name), value, ..]) = (first, rest)
        else {
            return Ok(first);
        };
        let mut updated: Vec<_> = entries
            .iter()
            .copied()
            .filter(|(key, _)| key != name)
            .collect();
        updated.push((name, *value));
        Ok(arena.object(&updated))
    }
}
use std::cmp::Ordering;
