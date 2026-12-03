#![doc = include_str!("../README.md")]

mod targeting;
mod value;

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;
pub use value::FlagValue;

// The upstream store indexes unnamed flags under a process-local UUID.
static UNNAMED_FLAG_SET_ID: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// JSON attributes supplied to evaluation. Use `targetingKey` for the subject's
/// stable identifier. The evaluator replaces any caller-supplied `$flagd`.
/// When evaluating targeting, each attribute may contain up to 128 nested
/// arrays or objects.
pub type Context = Map<String, Value>;

/// JSON metadata associated with a snapshot, flag, or resolution.
/// Entries hold strings, numbers, or booleans. During resolution, `null`
/// entries are omitted; a flag's `null` also removes an inherited value.
pub type Metadata = Map<String, Value>;

/// An owned, compiled set of flags. Share it between threads or replace it
/// with a new snapshot when your application obtains updated rules.
#[derive(Debug)]
pub struct FlagSet {
    flags: BTreeMap<String, BTreeMap<Option<String>, Flag>>,
    metadata: Metadata,
    deep_document: bool,
}

impl Drop for FlagSet {
    fn drop(&mut self) {
        if self.deep_document {
            // serde_json values and compiled rules can recursively drop.
            let flags = std::mem::take(&mut self.flags);
            let metadata = std::mem::take(&mut self.metadata);
            stacker::grow(DEEP_DOCUMENT_STACK, || drop((flags, metadata)));
        }
    }
}

/// A successful evaluation. If no variant was selected, the caller can use
/// its own fallback; [`Self::reason`] explains why.
#[derive(Debug, PartialEq)]
pub struct Resolution<'a, T = &'a Value> {
    /// The selected variant, if any. A selected JSON `null` is still a variant.
    pub variant: Option<Variant<'a, T>>,
    /// Why this result was returned.
    pub reason: Reason,
    /// Flag-set metadata overridden by flag metadata and then by `resolve`
    /// metadata from the targeting rule.
    pub metadata: Metadata,
}

impl<T: Copy> Resolution<'_, T> {
    /// Return just the selected variant's value, if any.
    pub fn value(&self) -> Option<T> {
        self.variant.as_ref().map(|variant| variant.value)
    }
}

/// A named variant and the value it supplies.
#[derive(Debug, PartialEq)]
pub struct Variant<'a, T = &'a Value> {
    pub name: &'a str,
    pub value: T,
}

/// The source of a selected variant, or a reason supplied by a targeting rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reason {
    Static,
    Default,
    Disabled,
    TargetingMatch,
    Custom(String),
}

impl Reason {
    /// Return the flagd reason code or the reason supplied by the rule.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Static => "STATIC",
            Self::Default => "DEFAULT",
            Self::Disabled => "DISABLED",
            Self::TargetingMatch => "TARGETING_MATCH",
            Self::Custom(reason) => reason,
        }
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An error that prevents a flag set from being loaded.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LoadError {
    #[error("flag document exceeds the maximum JSON depth of {limit}")]
    DocumentTooDeep { limit: usize },
    #[error("failed to expand evaluator references in flag data: {0}")]
    EvaluatorReferences(String),
    #[error("invalid flag set JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// An indexed flag's `state` is missing or is not `ENABLED` or `DISABLED`.
    #[error("flag {flag:?} must specify a state of \"ENABLED\" or \"DISABLED\"")]
    InvalidState { flag: String },
    #[error("flag {flag:?} has no variant named {variant:?} to use as its default")]
    InvalidDefault { flag: String, variant: String },
    /// A metadata value is an array or object. `flag` is `None` for flag-set metadata.
    #[error(
        "metadata {key:?}{} must be a string, number, boolean, or null",
        match .flag {
            Some(flag) => format!(" on flag {flag:?}"),
            None => " on the flag set".to_owned(),
        }
    )]
    InvalidMetadata { flag: Option<String>, key: String },
}

/// An error resolving a flag or converting its selected value to the requested type.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum EvaluationError {
    #[error("flag {key:?} was not found")]
    FlagNotFound { key: String },
    #[error("flag {key:?} variant {variant:?} is not a flagd {expected}")]
    TypeMismatch {
        key: String,
        variant: String,
        expected: &'static str,
        metadata: Metadata,
    },
    /// Targeting could not be compiled or evaluated, including when context is too deep.
    #[error("targeting for flag {key:?} failed: {message}")]
    Targeting {
        key: String,
        message: String,
        metadata: Metadata,
    },
    #[error("targeting for flag {key:?} selected unknown variant {variant:?}")]
    InvalidVariant {
        key: String,
        variant: String,
        metadata: Metadata,
    },
}

#[derive(Debug)]
struct Flag {
    disabled: bool,
    variants: BTreeMap<String, Value>,
    default_variant: Option<String>,
    targeting: Option<Result<datalogic_rs::Logic, String>>,
    metadata: Metadata,
}

#[derive(Deserialize)]
struct Document {
    flags: Definitions,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    metadata: Metadata,
}

#[derive(Deserialize)]
struct SharedEvaluators<'a> {
    #[serde(rename = "$evaluators", borrow)]
    entries: Option<BTreeMap<String, &'a serde_json::value::RawValue>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Definitions {
    Named(BTreeMap<String, Option<Definition>>),
    Listed(Vec<Option<NamedDefinition>>),
    Empty,
}

#[derive(Deserialize)]
struct NamedDefinition {
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    key: String,
    #[serde(flatten)]
    flag: Definition,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Definition {
    #[serde(default)]
    state: Value,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    variants: BTreeMap<String, Value>,
    default_variant: Option<String>,
    #[serde(default = "empty_targeting")]
    targeting: Value,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    metadata: Metadata,
}

fn deserialize_null_as_default<'de, T, D>(input: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(input)?.unwrap_or_default())
}

fn prepare_metadata(metadata: &mut Metadata, flag: Option<&str>) -> Result<(), LoadError> {
    for (key, value) in metadata {
        if matches!(value, Value::Array(_) | Value::Object(_)) {
            return Err(LoadError::InvalidMetadata {
                flag: flag.map(str::to_owned),
                key: key.clone(),
            });
        }
        value::normalize_large_numbers(value);
    }
    Ok(())
}

fn empty_targeting() -> Value {
    Value::Object(Map::new())
}

// Match encoding/json's container limit in the pinned Go toolchain.
const MAX_DOCUMENT_DEPTH: usize = 10_000;
const DEEP_DOCUMENT_THRESHOLD: usize = 512;
const DEEP_DOCUMENT_STACK: usize = 64 * 1024 * 1024;

fn check_document_depth(input: &[u8]) -> Result<usize, LoadError> {
    let mut depth = 0_usize;
    let mut max_depth = 0;
    let mut in_string = false;
    let mut bytes = input.iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if in_string => {
                bytes.next();
            }
            b'"' => in_string = !in_string,
            b'[' | b'{' if !in_string => {
                depth += 1;
                max_depth = max_depth.max(depth);
                if depth > MAX_DOCUMENT_DEPTH {
                    return Err(LoadError::DocumentTooDeep {
                        limit: MAX_DOCUMENT_DEPTH,
                    });
                }
            }
            b']' | b'}' if !in_string => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(max_depth)
}

fn parse_document_json<'a, T: Deserialize<'a>>(input: &'a [u8]) -> Result<T, serde_json::Error> {
    let mut parser = serde_json::Deserializer::from_slice(input);
    parser.disable_recursion_limit();
    let value = T::deserialize(&mut parser)?;
    parser.end()?;
    Ok(value)
}

impl FlagSet {
    /// Parse a flagd JSON document and compile its targeting rules.
    ///
    /// A broken targeting rule is reported when its flag is evaluated; it does
    /// not prevent callers from resolving unrelated flags in the snapshot.
    ///
    /// # Errors
    ///
    /// Returns a [`LoadError`] for malformed input, invalid defaults, missing
    /// or invalid states on indexed flags, and non-scalar metadata values.
    /// Raw JSON documents may nest up to 10,000 containers.
    pub fn from_json(input: impl AsRef<[u8]>) -> Result<Self, LoadError> {
        let input = input.as_ref();
        let deep_document = check_document_depth(input)? > DEEP_DOCUMENT_THRESHOLD;
        if deep_document {
            return stacker::grow(DEEP_DOCUMENT_STACK, || Self::load(input, true));
        }
        Self::load(input, false)
    }

    fn load(input: &[u8], deep_document: bool) -> Result<Self, LoadError> {
        let mut document: Value = parse_document_json(input)?;
        if document.get("$evaluators").is_some() {
            let shared: SharedEvaluators<'_> = parse_document_json(input)?;
            let mut evaluators = Map::new();
            for (name, raw) in shared.entries.unwrap_or_default() {
                // Go checks the original JSON token, including any interior whitespace.
                if raw.get().len() < 3 {
                    return Err(LoadError::EvaluatorReferences(format!(
                        "evaluator {name:?} is shorter than three JSON bytes"
                    )));
                }
                evaluators.insert(name, parse_document_json(raw.get().as_bytes())?);
            }
            targeting::expand_evaluator_references(&mut document, &evaluators);
        }
        let Document {
            flags,
            mut metadata,
        } = serde_json::from_value(document)?;
        prepare_metadata(&mut metadata, None)?;
        let definitions: Vec<_> = match flags {
            Definitions::Empty => Vec::new(),
            Definitions::Named(flags) => flags
                .into_iter()
                .map(|(key, definition)| (key, definition.unwrap_or_default()))
                .collect(),
            Definitions::Listed(flags) => flags
                .into_iter()
                .flatten()
                .map(|item| (item.key, item.flag))
                .collect(),
        };
        let mut flags = BTreeMap::<_, BTreeMap<_, _>>::new();
        for (key, mut definition) in definitions {
            let default_variant = definition.default_variant.filter(|key| !key.is_empty());
            if let Some(variant) = &default_variant
                && !definition.variants.contains_key(variant)
            {
                return Err(LoadError::InvalidDefault {
                    flag: key,
                    variant: variant.clone(),
                });
            }
            let flag_set_id = definition
                .metadata
                .get("flagSetId")
                .or_else(|| metadata.get("flagSetId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            // flagd validates defaults before its store skips unindexable entries.
            if key.is_empty() || flag_set_id.as_deref() == Some("") {
                continue;
            }
            let disabled = match definition.state.as_str() {
                Some("ENABLED") => false,
                Some("DISABLED") => true,
                _ => return Err(LoadError::InvalidState { flag: key }),
            };
            prepare_metadata(&mut definition.metadata, Some(&key))?;
            definition
                .variants
                .values_mut()
                .for_each(value::normalize_large_numbers);
            let targeting = (!definition.targeting.as_object().is_some_and(Map::is_empty))
                .then(|| targeting::compile(definition.targeting));
            let flag = Flag {
                disabled,
                variants: definition.variants,
                default_variant,
                targeting,
                metadata: definition.metadata,
            };
            flags.entry(key).or_default().insert(flag_set_id, flag);
        }
        Ok(Self {
            flags,
            metadata,
            deep_document,
        })
    }

    /// Iterate over flag keys in sorted order.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.flags.keys().map(String::as_str)
    }

    /// Return the flag-set metadata before applying any per-flag overrides.
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Resolve a flag using the current wall clock for `$flagd.timestamp`.
    pub fn resolve(&self, key: &str, context: &Context) -> Result<Resolution<'_>, EvaluationError> {
        self.resolve_at(key, context, unix_now())
    }

    /// Resolve to one of the supported [`FlagValue`] types, preserving the
    /// resolution details. A selected value that cannot be converted returns
    /// [`EvaluationError::TypeMismatch`].
    pub fn resolve_as<'a, T: FlagValue<'a>>(
        &'a self,
        key: &str,
        context: &Context,
    ) -> Result<Resolution<'a, T>, EvaluationError> {
        let resolution = self.resolve(key, context)?;
        let variant = match resolution.variant {
            Some(variant) => match T::read(variant.value) {
                Some(value) => Some(Variant {
                    name: variant.name,
                    value,
                }),
                None => {
                    return Err(EvaluationError::TypeMismatch {
                        key: key.into(),
                        variant: variant.name.into(),
                        expected: T::NAME,
                        metadata: resolution.metadata,
                    });
                }
            },
            None => None,
        };
        Ok(Resolution {
            variant,
            reason: resolution.reason,
            metadata: resolution.metadata,
        })
    }

    /// Return a typed flag value or the supplied fallback if no variant was
    /// selected. Evaluation and type errors propagate to the caller.
    pub fn resolve_or<'a, T: FlagValue<'a>>(
        &'a self,
        key: &str,
        context: &Context,
        fallback: T,
    ) -> Result<T, EvaluationError> {
        Ok(self.resolve_as(key, context)?.value().unwrap_or(fallback))
    }

    /// Resolve a flag within a particular `flagSetId`, using the current wall
    /// clock. An empty ID selects flags with no `flagSetId`.
    pub fn resolve_in(
        &self,
        flag_set_id: &str,
        key: &str,
        context: &Context,
    ) -> Result<Resolution<'_>, EvaluationError> {
        let scope = (!flag_set_id.is_empty()).then(|| flag_set_id.to_owned());
        let flag = self
            .flags
            .get(key)
            .and_then(|sets| sets.get(&scope))
            .ok_or_else(|| EvaluationError::FlagNotFound { key: key.into() })?;
        self.resolve_flag(flag, key, context, unix_now())
    }

    /// Resolve with an explicit Unix timestamp (whole seconds).
    ///
    /// Use for deterministic evaluations, time-based rules, or when a batch
    /// of evaluations should observe the same instant.
    pub fn resolve_at(
        &self,
        key: &str,
        context: &Context,
        unix_seconds: i64,
    ) -> Result<Resolution<'_>, EvaluationError> {
        let sets = self
            .flags
            .get(key)
            .ok_or_else(|| EvaluationError::FlagNotFound { key: key.into() })?;
        // For a single source, flagd keeps the last entry in its key index,
        // ordered by flagSetId. Only the highest named set and the unnamed
        // set can win this comparison.
        let (id, mut flag) = sets.last_key_value().expect("every indexed key has a flag");
        if let Some(id) = id
            && let Some(unnamed) = sets.get(&None)
            && id.as_str() < UNNAMED_FLAG_SET_ID.as_str()
        {
            flag = unnamed;
        }
        self.resolve_flag(flag, key, context, unix_seconds)
    }

    fn resolve_flag<'a>(
        &'a self,
        flag: &'a Flag,
        key: &str,
        context: &Context,
        unix_seconds: i64,
    ) -> Result<Resolution<'a>, EvaluationError> {
        let mut metadata = self.metadata.clone();
        metadata.extend(flag.metadata.clone());
        metadata.retain(|_, value| !value.is_null());
        if flag.disabled {
            return Ok(Resolution {
                variant: None,
                reason: Reason::Disabled,
                metadata,
            });
        }
        let (target, regular_reason) = match &flag.targeting {
            Some(rule) => {
                let targeting_error = |message| EvaluationError::Targeting {
                    key: key.into(),
                    message,
                    metadata: metadata.clone(),
                };
                let rule = rule
                    .as_ref()
                    .map_err(|message| targeting_error(message.clone()))?;
                let target = targeting::evaluate(rule, key, context, unix_seconds)
                    .map_err(targeting_error)?;
                let reason = if target.variant.is_some() {
                    Reason::TargetingMatch
                } else {
                    Reason::Default
                };
                (target, reason)
            }
            None => (
                targeting::Selection::default(),
                if flag.default_variant.is_some() {
                    Reason::Static
                } else {
                    Reason::Default
                },
            ),
        };
        let variant = match target
            .variant
            .as_deref()
            .or(flag.default_variant.as_deref())
        {
            Some(name) => match flag
                .variants
                .get_key_value(name)
                .filter(|_| !name.is_empty() || !target.explicit_resolve)
            {
                // A plain result may name a configured empty key, which Go
                // represents as a successful resolution with no variant.
                Some((name, _)) if name.is_empty() => None,
                Some((name, value)) => Some(Variant { name, value }),
                None => {
                    return Err(EvaluationError::InvalidVariant {
                        key: key.into(),
                        variant: name.into(),
                        metadata,
                    });
                }
            },
            None => None,
        };
        metadata.extend(target.metadata);
        Ok(Resolution {
            variant,
            reason: target.reason.unwrap_or(regular_reason),
            metadata,
        })
    }
}

fn unix_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs() as i64,
        Err(error) => {
            -(error.duration().as_secs() as i64) - i64::from(error.duration().subsec_nanos() != 0)
        }
    }
}
