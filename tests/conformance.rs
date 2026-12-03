//! OpenFeature flagd-testbed v3.12.0: https://github.com/open-feature/flagd-testbed
//!
//! Run the shared fixtures with `cargo test --test conformance conformance -- --ignored`.
//! Set `FLAGD_TESTBED` to a clone containing v3.12.0. Fixture inputs come from
//! the pinned Git object, so no checkout, network access, or running flagd is
//! needed. Set `FLAGD_GO_ORACLE` and omit the `conformance` filter to also run
//! the differential tests.
//!
//! The evaluator and selected provider features use the current v3
//! fractional algorithm. Legacy v1/v2 bucketing vectors are excluded;
//! the v2-tagged single-entry case is independent of bucketing. Provider
//! events and the deprecated no-default protocol behavior are out of scope.

#[path = "conformance/oracle.rs"]
mod oracle;

use std::{
    cell::{OnceCell, RefCell},
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

use flagd_eval::{EvaluationError, FlagSet, FlagValue, LoadError};
use gherkin::{Feature, GherkinEnv, Scenario, Step, StepType, Table};
use serde_json::{Map, Value, json};

const REVISION: &str = "17a38e210709d2920bca3c35017bca105d3b1b48";

struct Testbed(PathBuf);

impl Testbed {
    fn open() -> Self {
        Self(
            std::env::var_os("FLAGD_TESTBED")
                .map(PathBuf::from)
                .expect("set FLAGD_TESTBED to the pinned testbed clone; see README.md"),
        )
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.0)
            .args(args)
            .output()
            .expect("run git to read flagd-testbed");
        assert!(
            output.status.success(),
            "git {args:?} in {}: {}\n\
             Set FLAGD_TESTBED to a clone of https://github.com/open-feature/flagd-testbed \
             containing v3.12.0 ({REVISION}).",
            self.0.display(),
            String::from_utf8_lossy(&output.stderr),
        );
        output.stdout
    }

    fn read(&self, path: &str) -> Vec<u8> {
        self.git(&["show", &format!("{REVISION}:{path}")])
    }

    fn files(&self, directory: &str, suffix: &str) -> Vec<String> {
        let output = self.git(&["ls-tree", "--name-only", "-r", REVISION, "--", directory]);
        let paths: Vec<_> = String::from_utf8(output)
            .expect("UTF-8 testbed file names")
            .lines()
            .filter(|path| path.ends_with(suffix))
            .map(str::to_owned)
            .collect();
        assert!(!paths.is_empty(), "no {suffix} files under {directory}");
        paths
    }
}

#[derive(Clone, Copy)]
enum Suite {
    Evaluator,
    Provider,
}

struct Fixtures {
    default: Snapshot,
    selectors: BTreeMap<String, Snapshot>,
}

struct Snapshot {
    flags: FlagSet,
    bytes: Vec<u8>,
    oracle: OnceCell<Result<RefCell<oracle::Oracle>, String>>,
}

impl Snapshot {
    fn load(bytes: Vec<u8>, path: &str) -> Self {
        let flags =
            FlagSet::from_json(&bytes).unwrap_or_else(|error| panic!("load {path}: {error}"));
        Self {
            flags,
            bytes,
            oracle: OnceCell::new(),
        }
    }

    fn compare_with(
        &self,
        executable: &Path,
        request: &Request,
        context: &Map<String, Value>,
        details: &Details,
    ) -> Result<(), String> {
        self.oracle
            .get_or_init(|| oracle::Oracle::spawn(executable, &self.bytes).map(RefCell::new))
            .as_ref()
            .map_err(Clone::clone)?
            .borrow_mut()
            .compare(request, context, details)
    }
}

impl Fixtures {
    fn load(testbed: &Testbed, suite: Suite) -> Self {
        if matches!(suite, Suite::Evaluator) {
            // `missing-flag` must be absent for the error test, but is defined
            // in the smoke tests to exercise JSON Logic's `missing` operator.
            let testkit = "evaluator/flags/testkit-flags.json";
            let operators = "evaluator/flags/jsonlogic-operators-flags.json";
            return Self {
                default: Snapshot::load(testbed.read(testkit), testkit),
                selectors: BTreeMap::from([(
                    operators.to_owned(),
                    Snapshot::load(testbed.read(operators), operators),
                )]),
            };
        }
        let directory = "flags";
        let mut combined = json!({});
        let mut selectors = BTreeMap::new();
        for path in testbed.files(directory, ".json") {
            let bytes = testbed.read(&path);
            if let Some(name) = path
                .strip_prefix("flags/")
                .filter(|p| p.starts_with("selector-"))
            {
                selectors.insert(format!("rawflags/{name}"), Snapshot::load(bytes, &path));
            } else {
                let document = serde_json::from_slice(&bytes)
                    .unwrap_or_else(|error| panic!("parse {path}: {error}"));
                // Launchpad combines flag documents, but keeps selector files separate.
                merge(&mut combined, document);
            }
        }
        let default = Snapshot::load(combined.to_string().into_bytes(), "combined flags");
        Self { default, selectors }
    }

    fn select(&self, selector: &str) -> Result<&Snapshot, String> {
        match selector {
            "flags/allFlags.json" => Ok(&self.default),
            name => self
                .selectors
                .get(name)
                .ok_or_else(|| format!("unknown testbed selector {name:?}")),
        }
    }
}

fn merge(target: &mut Value, source: Value) {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => {
            for (key, value) in source {
                merge(target.entry(key).or_insert(Value::Null), value);
            }
        }
        (target, source) => *target = source,
    }
}

#[derive(Clone, Copy)]
enum ValueType {
    Boolean,
    String,
    Integer,
    Float,
    Object,
}

impl ValueType {
    fn parse(name: &str) -> Result<Self, String> {
        match name {
            "Boolean" => Ok(Self::Boolean),
            "String" => Ok(Self::String),
            "Integer" => Ok(Self::Integer),
            "Float" => Ok(Self::Float),
            "Object" => Ok(Self::Object),
            _ => Err(format!("unknown value type {name:?}")),
        }
    }

    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Boolean => value.is_boolean(),
            Self::String => value.is_string(),
            Self::Integer => value.is_i64() || value.is_u64(),
            Self::Float => value.is_f64(),
            Self::Object => value.is_object() || value.is_array(),
        }
    }

    fn value(self, text: &str) -> Result<Value, String> {
        let invalid = || format!("invalid testbed value {text:?}");
        let value = match self {
            Self::String => Value::String(text.to_owned()),
            Self::Float => {
                let number = text.parse::<f64>().map_err(|_| invalid())?;
                Value::Number(serde_json::Number::from_f64(number).ok_or_else(invalid)?)
            }
            // Some upstream tables escape JSON's structural double quotes.
            Self::Object if text.starts_with(r#"{\""#) => {
                serde_json::from_str(&text.replace(r#"\""#, "\"")).map_err(|_| invalid())?
            }
            _ => serde_json::from_str(text).map_err(|_| invalid())?,
        };
        if !self.accepts(&value) {
            return Err(invalid());
        }
        Ok(value)
    }
}

struct Request {
    key: String,
    kind: ValueType,
    fallback: Value,
}

#[derive(Debug, PartialEq)]
enum ErrorCode {
    NotFound,
    TypeMismatch,
    Parse,
    General,
}

impl ErrorCode {
    fn parse(text: &str) -> Result<Option<Self>, String> {
        match text {
            "" => Ok(None),
            "FLAG_NOT_FOUND" => Ok(Some(Self::NotFound)),
            "TYPE_MISMATCH" => Ok(Some(Self::TypeMismatch)),
            "PARSE_ERROR" => Ok(Some(Self::Parse)),
            "GENERAL" => Ok(Some(Self::General)),
            _ => Err(format!("unknown error code {text:?}")),
        }
    }
}

#[derive(Debug)]
struct Details {
    value: Value,
    variant: Option<String>,
    reason: String,
    metadata: Map<String, Value>,
    error: Option<ErrorCode>,
}

impl Request {
    fn evaluate(&self, flags: &FlagSet, context: &Map<String, Value>) -> Result<Details, String> {
        match self.kind {
            ValueType::Boolean => self.evaluate_as::<bool>(flags, context),
            ValueType::String => self.evaluate_as::<&str>(flags, context),
            ValueType::Integer => self.evaluate_as::<i64>(flags, context),
            ValueType::Float => self.evaluate_as::<f64>(flags, context),
            ValueType::Object => self.evaluate_as::<&Map<String, Value>>(flags, context),
        }
    }

    fn evaluate_as<'a, T: FlagValue<'a> + serde::Serialize>(
        &self,
        flags: &'a FlagSet,
        context: &Map<String, Value>,
    ) -> Result<Details, String> {
        let fallback = |reason: &str, error, variant, metadata| Details {
            value: self.fallback.clone(),
            variant,
            reason: reason.to_owned(),
            metadata,
            error,
        };
        let error = |code, variant, metadata| fallback("ERROR", Some(code), variant, metadata);
        match flags.resolve_as::<T>(&self.key, context) {
            Ok(result) => match result.variant {
                Some(variant) => Ok(Details {
                    value: serde_json::to_value(variant.value)
                        .map_err(|error| error.to_string())?,
                    variant: Some(variant.name.to_owned()),
                    reason: result.reason.as_str().to_owned(),
                    metadata: result.metadata,
                    error: None,
                }),
                None => Ok(fallback(
                    result.reason.as_str(),
                    None,
                    None,
                    result.metadata,
                )),
            },
            Err(EvaluationError::TypeMismatch {
                variant, metadata, ..
            }) => Ok(error(ErrorCode::TypeMismatch, Some(variant), metadata)),
            Err(EvaluationError::FlagNotFound { .. }) => {
                Ok(error(ErrorCode::NotFound, None, Map::new()))
            }
            Err(EvaluationError::Targeting { metadata, .. }) => {
                Ok(error(ErrorCode::Parse, None, metadata))
            }
            Err(EvaluationError::InvalidVariant { metadata, .. }) => {
                Ok(error(ErrorCode::General, None, metadata))
            }
            Err(other) => Err(format!("unhandled evaluator error: {other:?}")),
        }
    }
}

type Examples<'a> = BTreeMap<&'a str, &'a str>;

fn expand(template: &str, examples: &Examples<'_>) -> Result<String, String> {
    let mut rest = template;
    let mut text = String::new();
    while let Some((prefix, placeholder)) = rest.split_once('<') {
        let (name, suffix) = placeholder
            .split_once('>')
            .ok_or_else(|| format!("unclosed placeholder in {template:?}"))?;
        let value = examples
            .get(name)
            .ok_or_else(|| format!("no examples column for <{name}>"))?;
        text.push_str(prefix);
        text.push_str(value);
        rest = suffix;
    }
    text.push_str(rest);
    Ok(text)
}

fn table_rows(table: &Table) -> Result<(&[String], &[Vec<String>]), String> {
    match table.rows.split_first() {
        Some((header, rows)) if !rows.is_empty() => Ok((header, rows)),
        _ => Err("table has no data rows".into()),
    }
}

fn check<T: std::fmt::Debug + PartialEq>(actual: T, expected: T) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("expected {expected:?}, got {actual:?}"))
    }
}

fn assert_metadata(
    details: &Details,
    table: &Table,
    examples: &Examples<'_>,
) -> Result<(), String> {
    let (header, rows) = table_rows(table)?;
    check(
        header,
        &["key", "metadata_type", "value"].map(str::to_owned),
    )?;
    for row in rows {
        let [key, kind, value] = row.as_slice() else {
            return Err(format!("invalid metadata row {row:?}"));
        };
        let key = expand(key, examples)?;
        let expected =
            ValueType::parse(&expand(kind, examples)?)?.value(&expand(value, examples)?)?;
        check(details.metadata.get(&key), Some(&expected))
            .map_err(|error| format!("metadata key {key:?}: {error}"))?;
    }
    Ok(())
}

struct Case<'a> {
    snapshot: &'a Snapshot,
    oracle_executable: Option<&'a Path>,
    request: Option<Request>,
    context: Map<String, Value>,
    details: Option<Details>,
    assertions: usize,
    semver_extension: bool,
}

impl<'a> Case<'a> {
    fn step(
        &mut self,
        step: &Step,
        examples: &Examples<'_>,
        fixtures: &'a Fixtures,
    ) -> Result<(), String> {
        let text = expand(&step.value, examples)?;
        let metadata_step = (StepType::Then, "the resolved metadata should contain");
        if step.docstring.is_some()
            || step.table.is_some() && (step.ty, text.as_str()) != metadata_step
        {
            return Err("unexpected step argument".into());
        }
        match step.ty {
            StepType::Given if self.details.is_none() => self.given(&text, fixtures),
            StepType::When
                if text == "the flag was evaluated with details" && self.details.is_none() =>
            {
                let request = self.request.as_ref().ok_or("missing flag request")?;
                let details = request.evaluate(&self.snapshot.flags, &self.context)?;
                if let Some(executable) = self.oracle_executable.filter(|_| !self.semver_extension)
                {
                    self.snapshot
                        .compare_with(executable, request, &self.context, &details)?;
                }
                self.details = Some(details);
                Ok(())
            }
            StepType::Then => {
                if self.semver_extension {
                    self.assert_semver_extension(&text)?;
                } else {
                    self.assert(step, &text, examples)?;
                }
                self.assertions += 1;
                Ok(())
            }
            _ => Err(format!("unhandled step: {text}")),
        }
    }

    fn assert_semver_extension(&self, text: &str) -> Result<(), String> {
        let expected_go = argument(text, r#"the resolved details value should be ""#)
            .ok_or_else(|| format!("unhandled sem_ver extension assertion: {text}"))?;
        let details = self.details.as_ref().ok_or("missing evaluation details")?;
        check(&details.value, &json!("no-match"))?;
        check(details.variant.as_deref(), Some("no-match"))?;
        check(details.reason.as_str(), "TARGETING_MATCH")?;
        check(details.error.as_ref(), None)?;

        let expected_go = Details {
            value: json!(expected_go),
            variant: Some(expected_go.into()),
            reason: "TARGETING_MATCH".into(),
            metadata: Map::new(),
            error: None,
        };
        self.snapshot.compare_with(
            self.oracle_executable.ok_or("set FLAGD_GO_ORACLE")?,
            self.request.as_ref().ok_or("missing flag request")?,
            &self.context,
            &expected_go,
        )
    }

    fn given(&mut self, text: &str, fixtures: &'a Fixtures) -> Result<(), String> {
        match text {
            "an evaluator"
            | "a stable flagd provider"
            | "a metadata flagd provider"
            | r#"an option "cache" of type "CacheType" with value "disabled""# => return Ok(()),
            _ => {}
        }
        if let Some(selector) = argument(
            text,
            r#"an option "selector" of type "String" with value ""#,
        ) {
            self.snapshot = fixtures.select(selector)?;
        } else if let Some(key) =
            argument(text, r#"a context containing a targeting key with value ""#)
        {
            self.context.insert("targetingKey".into(), key.into());
        } else if let Some((key, rest)) = text
            .strip_prefix(r#"a context containing a key ""#)
            .and_then(|text| text.split_once(r#"", with type ""#))
        {
            let (kind, value) = rest
                .split_once(r#"" and with value ""#)
                .and_then(|(kind, value)| Some((kind, value.strip_suffix('"')?)))
                .ok_or("unhandled context step")?;
            self.context
                .insert(key.into(), ValueType::parse(kind)?.value(value)?);
        } else if let Some((outer, rest)) = text
            .strip_prefix(r#"a context containing a nested property with outer key ""#)
            .and_then(|text| text.split_once(r#"" and inner key ""#))
        {
            let (inner, value) = rest
                .split_once(r#"", with value ""#)
                .and_then(|(key, value)| Some((key, value.strip_suffix('"')?)))
                .ok_or("unhandled nested context step")?;
            self.context
                .entry(outer)
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or("nested context conflicts with non-object value")?
                .insert(inner.into(), value.into());
        } else if let Some((kind, rest)) = text
            .strip_prefix("a ")
            .and_then(|text| text.split_once(r#"-flag with key ""#))
        {
            let (key, value) = rest
                .split_once(r#"" and a fallback value ""#)
                .or_else(|| rest.split_once(r#"" and a default value ""#))
                .and_then(|(key, value)| Some((key, value.strip_suffix('"')?)))
                .ok_or("unhandled flag request")?;
            if self.request.is_some() {
                return Err("more than one flag request".into());
            }
            let kind = ValueType::parse(kind)?;
            self.request = Some(Request {
                key: key.to_owned(),
                kind,
                fallback: kind.value(value)?,
            });
        } else {
            return Err(format!("unhandled setup: {text}"));
        }
        Ok(())
    }

    fn assert(&self, step: &Step, text: &str, examples: &Examples<'_>) -> Result<(), String> {
        let details = self.details.as_ref().ok_or("assertion before evaluation")?;
        if let Some(value) = argument(text, "the resolved details value should be \"") {
            let kind = self.request.as_ref().ok_or("missing flag request")?.kind;
            check(&details.value, &kind.value(value)?)
        } else if let Some(variant) = argument(text, "the variant should be \"") {
            check(details.variant.as_deref(), Some(variant))
        } else if let Some(reason) = argument(text, "the reason should be \"") {
            check(details.reason.as_str(), reason)
        } else if let Some(code) = argument(text, "the error-code should be \"") {
            check(details.error.as_ref(), ErrorCode::parse(code)?.as_ref())
        } else if text == "the resolved metadata is empty" {
            check(&details.metadata, &Map::new())
        } else if text == "the resolved metadata should contain" {
            assert_metadata(
                details,
                step.table().ok_or("missing metadata table")?,
                examples,
            )
        } else {
            Err(format!("unhandled assertion: {text}"))
        }
    }
}

fn argument<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.strip_prefix(prefix)?.strip_suffix('"')
}

fn run_case(
    path: &str,
    feature: &Feature,
    scenario: &Scenario,
    examples: &Examples<'_>,
    fixtures: &Fixtures,
    oracle_executable: Option<&Path>,
    semver_extension: bool,
) -> Result<(), String> {
    let snapshot = if path == "evaluator/gherkin/jsonlogic-operators.feature" {
        fixtures.select("evaluator/flags/jsonlogic-operators-flags.json")?
    } else {
        &fixtures.default
    };
    let mut case = Case {
        snapshot,
        oracle_executable,
        request: None,
        context: Map::new(),
        details: None,
        assertions: 0,
        semver_extension,
    };
    let steps = feature
        .background
        .iter()
        .flat_map(|bg| &bg.steps)
        .chain(&scenario.steps);
    for step in steps {
        case.step(step, examples, fixtures).map_err(|error| {
            format!(
                "step {} ({step}): {error}; details: {:?}",
                step.position.line, case.details
            )
        })?;
    }
    if case.assertions == 0 {
        return Err("case has no assertions".into());
    }
    Ok(())
}

fn semver_extension(scenario: &Scenario) -> bool {
    scenario.tags.iter().any(|tag| {
        matches!(
            tag.as_str(),
            "semver-v-prefix" | "semver-partial-version" | "semver-numeric-context"
        )
    })
}

fn excluded(path: &str, scenario: &Scenario, examples_tags: &[String]) -> bool {
    let tagged = |tag: &str| {
        scenario
            .tags
            .iter()
            .chain(examples_tags)
            .any(|entry| entry == tag)
    };
    // The evaluator implements fractional v3 (deterministic CBOR seed).
    // Single-entry distribution is independent of the hashing input.
    let single_entry = scenario.name
        == "Fractional operator with single entry always resolves to the only variant";
    tagged("fractional-v1")
        || tagged("fractional-v2") && !single_entry
        || tagged("deprecated")
        || path == "gherkin/metadata.feature" && tagged("metadata-change")
}

fn run(suite: Suite, semver_extensions_only: bool) -> usize {
    let testbed = Testbed::open();
    let fixtures = Fixtures::load(&testbed, suite);
    let oracle_executable = std::env::var_os("FLAGD_GO_ORACLE").map(PathBuf::from);
    let paths = match suite {
        Suite::Evaluator => testbed.files("evaluator/gherkin", ".feature"),
        // The other root features exercise connectivity, config, events,
        // caching, context enrichment, or sync, which are provider concerns.
        Suite::Provider => [
            "disabled",
            "evaluation",
            "metadata",
            "selector",
            "targeting",
        ]
        .map(|name| format!("gherkin/{name}.feature"))
        .to_vec(),
    };
    let mut failures = Vec::new();
    let mut executed = 0;
    let mut skipped = 0;
    for path in paths {
        let source = String::from_utf8(testbed.read(&path)).expect("UTF-8 Gherkin source");
        let feature = Feature::parse(&source, GherkinEnv::default())
            .unwrap_or_else(|error| panic!("{path}: {error}"));
        assert!(feature.rules.is_empty(), "{path}: unhandled Rule blocks");
        assert!(!feature.scenarios.is_empty(), "{path}: no scenarios");
        for scenario in &feature.scenarios {
            let mut run_row = |line, examples: &Examples<'_>, tags: &[String]| {
                if if semver_extensions_only {
                    !semver_extension(scenario)
                } else {
                    semver_extension(scenario) || excluded(&path, scenario, tags)
                } {
                    skipped += 1;
                    return;
                }
                executed += 1;
                if let Err(error) = run_case(
                    &path,
                    &feature,
                    scenario,
                    examples,
                    &fixtures,
                    oracle_executable.as_deref(),
                    semver_extensions_only,
                ) {
                    failures.push(format!("{path}:{line} ({}): {error}", scenario.name));
                }
            };
            if scenario.examples.is_empty() {
                run_row(scenario.position.line, &Examples::new(), &[]);
            }
            for examples in &scenario.examples {
                let table = examples.table.as_ref().expect("Examples must have a table");
                let (header, rows) =
                    table_rows(table).unwrap_or_else(|error| panic!("{path}: {error}"));
                for (index, cells) in rows.iter().enumerate() {
                    let row: Examples<'_> = header
                        .iter()
                        .map(String::as_str)
                        .zip(cells.iter().map(String::as_str))
                        .collect();
                    assert_eq!(row.len(), header.len(), "{path}: invalid Examples row");
                    run_row(table.position.line + index + 1, &row, &examples.tags);
                }
            }
        }
    }
    assert!(executed > 0, "no conformance cases were run");
    if semver_extensions_only {
        eprintln!(
            "flagd-testbed: {executed} sem_ver extension cases checked against both contracts"
        );
    } else {
        eprintln!("flagd-testbed: {executed} cases executed, {skipped} excluded");
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    executed
}

#[test]
#[ignore = "requires the upstream testbed checkout; see README.md"]
fn evaluator_conformance() {
    run(Suite::Evaluator, false);
}

#[test]
#[ignore = "requires the upstream testbed checkout; see README.md"]
fn evaluation_from_provider_conformance() {
    run(Suite::Provider, false);
}

#[test]
#[ignore = "requires the upstream testbed checkout and pinned Go oracle; see README.md"]
fn semver_extension_rows_match_their_respective_contracts() {
    assert_eq!(run(Suite::Evaluator, true), 17);
    assert_eq!(run(Suite::Provider, true), 17);
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn set_and_contains_extensions_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let cases = [
        (
            "set-replace",
            json!({"set": [{"var": "record"}, "region", "new"]}),
            "{keep:false,region:new}",
        ),
        (
            "set-literal-key",
            json!({"set": [{"var": "record"}, "a.b", 7]}),
            "{a.b:7,keep:false,region:old}",
        ),
        (
            "set-invalid-key",
            json!({"set": [{"var": "record"}, 7, "new"]}),
            "{keep:false,region:old}",
        ),
        (
            "set-scalar",
            json!({"set": ["unchanged", "field", true]}),
            "unchanged",
        ),
        (
            "contains-all-empty",
            json!({"contains_all": [[1], []]}),
            "true",
        ),
        (
            "contains-any-mixed",
            json!({"contains_any": [[1], ["1"]]}),
            "false",
        ),
        (
            "contains-none-null",
            json!({"contains_none": [null, [1]]}),
            "true",
        ),
        (
            "contains-all-number",
            json!({"contains_all": [[1.0], [1]]}),
            "true",
        ),
        (
            "contains-any-composite",
            json!({"contains_any": [[[1]], [[1]]]}),
            "",
        ),
    ];
    let flags: Map<_, _> = cases
        .iter()
        .map(|(key, rule, variant)| {
            (
                (*key).into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "fallback",
                    "variants": {"fallback": "fallback", (*variant): "selected"}, "targeting": rule
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "set and contains extensions",
    );
    let context = json!({"record":{"region":"old","keep":false}});
    let context = context.as_object().unwrap();
    for (key, _, variant) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("fallback"),
        };
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        if variant.is_empty() {
            assert_eq!(details.error, Some(ErrorCode::Parse), "{key}");
        } else {
            assert_eq!(details.variant.as_deref(), Some(variant), "{key}");
        }
    }
    assert_eq!(context["record"]["region"], "old");
    eprintln!("9 exact set and contains extension matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn conditional_alias_and_extrema_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let cases = [
        (
            "alias",
            json!({"?:": [false, {"unknown_operator": []}, true]}),
            "true",
        ),
        ("alias-single", json!({"?:": [true]}), "true"),
        ("alias-empty", json!({"?:": []}), "fallback"),
        ("max", json!({"max": [-5, "2", 1]}), "2"),
        ("min", json!({"min": [-5, "2", 1]}), "-5"),
        ("max-empty", json!({"max": []}), "fallback"),
        ("min-scalar", json!({"min": 5}), "fallback"),
        ("abs", json!({"abs": "-5"}), "5"),
    ];
    let flags: Map<_, _> = cases.iter().map(|(key, rule, _)| ((*key).into(), json!({
        "state": "ENABLED", "defaultVariant": "fallback",
        "variants": {"fallback": "fallback", "true": "true", "2": "2", "-5": "-5", "5": "5"},
        "targeting": rule
    }))).collect();
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "conditional alias and extrema",
    );
    let context = Map::new();
    for (key, _, expected) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("fallback"),
        };
        let details = request.evaluate(&snapshot.flags, &context).unwrap();
        snapshot
            .compare_with(&binary, &request, &context, &details)
            .unwrap();
        assert_eq!(details.variant.as_deref(), Some(expected), "{key}");
        assert_eq!(
            details.reason,
            if expected == "fallback" {
                "DEFAULT"
            } else {
                "TARGETING_MATCH"
            }
        );
    }
    eprintln!("8 exact conditional alias and extrema matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn missing_and_null_context_values_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let values = json!({
        "null": null, "blank": "", "false": false, "zero": 0,
        "object": {"null": null, "value": "found"}, "array": [null, "found"]
    });
    // Each expected variant is the targeting result's serialized key.
    // "default" is selected only when the targeting result itself is null.
    let cases = [
        (
            "var-absent",
            json!({"var": ["absent", "fallback"]}),
            "fallback",
        ),
        ("var-null", json!({"var": ["null", "fallback"]}), "fallback"),
        ("var-no-default", json!({"var": "null"}), "default"),
        (
            "var-blank",
            json!({"if": [{"===": [{"var": ["blank", "fallback"]}, ""]}, "blank", null]}),
            "blank",
        ),
        ("var-false", json!({"var": ["false", "fallback"]}), "false"),
        ("var-zero", json!({"var": ["zero", "fallback"]}), "0"),
        (
            "var-null-parent",
            json!({"var": ["null.child", "fallback"]}),
            "fallback",
        ),
        (
            "var-null-leaf",
            json!({"var": ["object.null", "fallback"]}),
            "fallback",
        ),
        (
            "var-null-element",
            json!({"var": ["array.0", "fallback"]}),
            "fallback",
        ),
        (
            "var-found-element",
            json!({"var": ["array.1", "fallback"]}),
            "found",
        ),
        (
            "missing-mixed",
            json!({"missing": ["null", "false", "absent", "zero", "blank"]}),
            "[null,absent]",
        ),
        (
            "missing-nested",
            json!({"missing": ["object.null", "object.value", "array.0", "array.1", "array.2"]}),
            "[object.null,array.0,array.2]",
        ),
        (
            "missing-none",
            json!({"missing": ["blank", "false", "zero"]}),
            "[]",
        ),
        (
            "missing-some-meets",
            json!({"missing_some": [3, ["null", "zero", "absent", "false", "blank"]]}),
            "[]",
        ),
        (
            "missing-some-short",
            json!({"missing_some": [4, ["null", "zero", "absent", "false", "blank"]]}),
            "[null,absent]",
        ),
        (
            "missing-some-zero",
            json!({"missing_some": [0, ["null", "absent"]]}),
            "[]",
        ),
    ];
    let flags: Map<_, _> = cases
        .iter()
        .map(|(key, rule, expected)| {
            (
                (*key).into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "default",
                    "variants": {"default": "default", (*expected): expected}, "targeting": rule
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "missing and null context",
    );
    let context = values.as_object().unwrap();
    for (key, _, expected) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("fallback"),
        };
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        assert_eq!(details.variant.as_deref(), Some(expected), "{key}");
        assert_eq!(
            details.reason,
            if expected == "default" {
                "DEFAULT"
            } else {
                "TARGETING_MATCH"
            },
            "{key}"
        );
    }
    eprintln!("16 exact missing/null context matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn lazy_and_or_preserve_operands_like_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let invalid = json!({"unknown_operator": []});
    let cases = [
        ("and-first-falsy", json!({"and": [0, invalid]}), Some("0")),
        (
            "and-first-null",
            json!({"and": [null, invalid]}),
            Some("fallback"),
        ),
        (
            "and-first-empty-array",
            json!({"and": [[], invalid]}),
            Some("[]"),
        ),
        (
            "and-last-truthy",
            json!({"and": [true, "chosen"]}),
            Some("chosen"),
        ),
        ("and-empty", json!({"and": []}), Some("fallback")),
        ("and-evaluates-error", json!({"and": [true, invalid]}), None),
        (
            "or-first-truthy",
            json!({"or": ["chosen", invalid]}),
            Some("chosen"),
        ),
        ("or-first-array", json!({"or": [[1], invalid]}), Some("[1]")),
        ("or-last-falsy", json!({"or": [null, 0]}), Some("0")),
        (
            "or-last-truthy",
            json!({"or": [false, "chosen"]}),
            Some("chosen"),
        ),
        ("or-empty", json!({"or": []}), Some("fallback")),
        ("or-evaluates-error", json!({"or": [false, invalid]}), None),
    ];
    let flags: Map<_, _> = cases.iter().map(|(key, rule, _)| ((*key).into(), json!({
        "state": "ENABLED", "defaultVariant": "fallback",
        "variants": {"fallback": "fallback", "0": "0", "[]": "[]", "[1]": "[1]", "chosen": "chosen"},
        "targeting": rule
    }))).collect();
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "lazy and/or",
    );
    let context = Map::new();
    for (key, _, expected) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("caller"),
        };
        let details = request.evaluate(&snapshot.flags, &context).unwrap();
        snapshot
            .compare_with(&binary, &request, &context, &details)
            .unwrap();
        assert_eq!(details.variant.as_deref(), expected, "{key}");
        assert_eq!(
            details.error,
            expected.is_none().then_some(ErrorCode::Parse),
            "{key}"
        );
        if let Some(expected) = expected {
            assert_eq!(
                details.reason,
                if expected == "fallback" {
                    "DEFAULT"
                } else {
                    "TARGETING_MATCH"
                },
                "{key}"
            );
        }
    }
    eprintln!("12 exact lazy and/or matches against pinned Go flagd");
}

const NEGATIVE_WEIGHT: &[u8] = br#"{"flags":{"sample":{
    "state":"ENABLED","defaultVariant":"off","variants":{"on":true,"off":false},
    "targeting":{"fractional":["seed",["off",-1e30],["on",1]]}
}}}"#;

#[test]
fn fractional_clamps_negative_integral_weights_before_narrowing() {
    let flags = FlagSet::from_json(NEGATIVE_WEIGHT).unwrap();
    let result = flags.resolve_as::<bool>("sample", &Map::new()).unwrap();
    assert_eq!(result.value(), Some(true));
    assert_eq!(result.reason, flagd_eval::Reason::TargetingMatch);
    eprintln!("Fractional spec: negative integral weight below i64::MIN clamps to zero");
}

#[test]
#[ignore = "requires the pinned Go oracle; characterizes a numeric conversion quirk"]
fn go_rejects_fractional_weights_below_int64_min() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut oracle = oracle::Oracle::spawn(&binary, NEGATIVE_WEIGHT).unwrap();
    let result = oracle.evaluate("sample", "Boolean", &Map::new()).unwrap();
    assert!(result.error.is_empty(), "{result:?}");
    assert_eq!(result.value, false);
    assert_eq!(result.reason, "DEFAULT");
    eprintln!("Pinned Go falls back for a negative integral weight below i64::MIN");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn string_and_membership_boundaries_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let cases = [
        (
            "unicode-index",
            json!({"substr": ["a猫🦊z", 1, 2]}),
            Some("猫🦊"),
        ),
        (
            "negative-offset",
            json!({"substr": ["a猫🦊z", -2]}),
            Some("🦊z"),
        ),
        (
            "negative-length",
            json!({"substr": ["a猫🦊z", 1, -1]}),
            Some("猫🦊"),
        ),
        (
            "outside-range",
            json!({"substr": ["a猫🦊z", -20, 1]}),
            Some("a猫🦊z"),
        ),
        ("reversed-range", json!({"substr": ["abc", 2, -2]}), None),
        ("numeric-text", json!({"substr": [1234, 1, 2]}), Some("23")),
        (
            "cat-single",
            json!({"cat": [" \u{2003}a "]}),
            Some(" \u{2003}a "),
        ),
        (
            "cat-many",
            json!({"cat": ["\u{2003}a", null, 2, "\u{2003}"]}),
            Some("a2"),
        ),
        ("cat-invalid", json!({"cat": ["a", true]}), None),
        (
            "in-unicode",
            json!({"in": ["猫🦊", "a猫🦊z"]}),
            Some("true"),
        ),
        ("in-empty-string", json!({"in": ["", "abc"]}), Some("true")),
        (
            "in-missing-haystack",
            json!({"in": ["a", null]}),
            Some("false"),
        ),
        ("in-range-lower", json!({"in": [1, [[1, 3]]]}), Some("true")),
        ("in-range-upper", json!({"in": [3, [[1, 3]]]}), Some("true")),
        (
            "in-range-outside",
            json!({"in": [4, [[1, 3]]]}),
            Some("false"),
        ),
        ("in-range-missing-bound", json!({"in": [1, [[1]]]}), None),
    ];
    let flags: Map<_, _> = cases.iter().map(|(key, rule, expected)| ((*key).into(), json!({
        "state": "ENABLED", "defaultVariant": "fallback",
        "variants": {"fallback": "fallback", (expected.unwrap_or("invalid")): "selected"},
        "targeting": rule
    }))).collect();
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "string boundaries",
    );
    let context = Map::new();
    for (key, _, expected) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("caller"),
        };
        let details = request.evaluate(&snapshot.flags, &context).unwrap();
        snapshot
            .compare_with(&binary, &request, &context, &details)
            .unwrap();
        assert_eq!(details.variant.as_deref(), expected, "{key}");
        assert_eq!(
            details.error,
            expected.is_none().then_some(ErrorCode::Parse),
            "{key}"
        );
    }
    eprintln!("16 exact string and membership boundary matches against pinned Go flagd");
}

const SEMVER_OPERANDS: &[u8] = br#"{"flags":{
    "left":{"state":"ENABLED","defaultVariant":"null","variants":{"null":"null","true":"true","false":"false"},
        "targeting":{"sem_ver":[{"var":"version"},"=","2.0.0"]}},
    "right":{"state":"ENABLED","defaultVariant":"null","variants":{"null":"null","true":"true","false":"false"},
        "targeting":{"sem_ver":["2.0.0","=",{"var":"version"}]}}
}}"#;

#[test]
fn semver_requires_strings_on_both_sides() {
    let flags = FlagSet::from_json(SEMVER_OPERANDS).unwrap();
    for key in ["left", "right"] {
        for number in [json!(2), json!(2.0), json!(2.1)] {
            let context = Map::from_iter([("version".into(), number)]);
            let result = flags.resolve_as::<&str>(key, &context).unwrap();
            assert_eq!(result.value(), Some("null"));
            assert_eq!(result.reason, flagd_eval::Reason::Default);
        }
        let context = Map::from_iter([("version".into(), json!("2.0.0"))]);
        assert_eq!(
            flags.resolve_as::<&str>(key, &context).unwrap().value(),
            Some("true")
        );
    }
    eprintln!("6 numeric sem_ver operands return null; both string controls match");
}

#[test]
fn semver_requires_complete_unprefixed_versions() {
    let flags = FlagSet::from_json(SEMVER_OPERANDS).unwrap();
    for key in ["left", "right"] {
        for (version, expected) in [
            ("2", "null"),
            ("2.0", "null"),
            ("v2.0.0", "null"),
            ("V2.0.0", "null"),
            ("2.0.0", "true"),
            ("2.0.0+build", "true"),
            ("2.0.0-rc.1", "false"),
        ] {
            let context = Map::from_iter([("version".into(), json!(version))]);
            let result = flags.resolve_as::<&str>(key, &context).unwrap();
            assert_eq!(result.value(), Some(expected), "{key}: {version}");
            assert_eq!(
                result.reason == flagd_eval::Reason::Default,
                expected == "null"
            );
        }
    }
    eprintln!("14 spec sem_ver assertions for complete, partial, and prefixed versions passed");
}

#[test]
#[ignore = "requires the pinned Go oracle; tests Go extensions rather than the spec"]
fn go_semver_accepts_partial_and_prefixed_versions() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut oracle = oracle::Oracle::spawn(&binary, SEMVER_OPERANDS).unwrap();
    for key in ["left", "right"] {
        for version in ["2", "2.0", "v2.0.0", "V2.0.0"] {
            let context = Map::from_iter([("version".into(), json!(version))]);
            let reply = oracle.evaluate(key, "String", &context).unwrap();
            assert!(reply.error.is_empty(), "{reply:?}");
            assert_eq!(reply.value, "true", "{key}: {version}");
            assert_eq!(reply.reason, "TARGETING_MATCH");
        }
    }
    eprintln!("8 Go sem_ver extension cases accepted partial or prefixed versions");
}

#[test]
#[ignore = "requires the pinned Go oracle; tests Go's extension rather than the spec"]
fn go_semver_coerces_numeric_operands() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut oracle = oracle::Oracle::spawn(&binary, SEMVER_OPERANDS).unwrap();
    let context = Map::from_iter([("version".into(), json!(2))]);
    for key in ["left", "right"] {
        let reply = oracle.evaluate(key, "String", &context).unwrap();
        assert!(reply.error.is_empty(), "{reply:?}");
        assert_eq!(reply.value, "true", "{reply:?}");
        assert_eq!(reply.reason, "TARGETING_MATCH");
    }
    eprintln!("Pinned Go coerces numeric sem_ver operands on both sides");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn fractional_weight_boundaries_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let cases = [
        ("max", json!(["seed", ["on", 2147483647]]), true),
        (
            "max-total",
            json!(["seed", ["on", 2147483646], ["on"]]),
            true,
        ),
        (
            "overflow",
            json!(["seed", ["on", 2147483647], ["on"]]),
            false,
        ),
        (
            "single-overflow",
            json!(["seed", ["on", 2147483648_i64]]),
            false,
        ),
        ("fractional", json!(["seed", ["on", 0.5]]), false),
        (
            "computed-integer",
            json!(["seed", ["on", {"/": [2, 2]}]]),
            true,
        ),
        (
            "computed-fraction",
            json!(["seed", ["on", {"/": [1, 2]}]]),
            false,
        ),
        ("clamped", json!(["seed", ["off", -1], ["on"]]), true),
        ("all-zero", json!(["seed", ["on", -1], ["on", 0]]), false),
    ];
    let flags: Map<_, _> = cases
        .iter()
        .map(|(key, arguments, _)| {
            (
                (*key).into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "off",
                    "variants": {"on": true, "off": false},
                    "targeting": {"fractional": arguments}
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "fractional weight boundaries",
    );
    let context = Map::new();
    for (key, _, matched) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        let details = request.evaluate(&snapshot.flags, &context).unwrap();
        snapshot
            .compare_with(&binary, &request, &context, &details)
            .unwrap();
        assert_eq!(details.value, json!(matched), "{key}");
        assert_eq!(
            details.reason,
            if matched {
                "TARGETING_MATCH"
            } else {
                "DEFAULT"
            },
            "{key}"
        );
    }
    eprintln!("9 exact fractional weight boundary matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn reserved_flagd_context_matches_go() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let snapshot = Snapshot::load(
        br#"{
        "flags": {"context": {
            "state": "ENABLED", "defaultVariant": "off",
            "variants": {"on": true, "off": false},
            "targeting": {"if": [{"and": [
                {"===": [{"var": "$flagd.flagKey"}, "context"]},
                {">=": [{"var": "$flagd.timestamp"}, {"var": "earliest"}]},
                {"<=": [{"var": "$flagd.timestamp"}, {"var": "latest"}]},
                {"===": [{"var": ["$flagd.extra", "missing"]}, "missing"]},
                {"===": [{"var": "targetingKey"}, "subject"]}
            ]}, "on", "off"]}
        }}
    }"#
        .to_vec(),
        "reserved context",
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let request = Request {
        key: "context".into(),
        kind: ValueType::Boolean,
        fallback: json!(false),
    };
    for conflicting in [
        json!({"timestamp": 0, "flagKey": "wrong", "extra": true}),
        json!("wrong"),
    ] {
        let context = json!({
            "$flagd": conflicting, "targetingKey": "subject",
            "earliest": now.saturating_sub(60), "latest": now + 60
        });
        let context = context.as_object().unwrap();
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        assert_eq!(details.value, json!(true));
    }
    eprintln!("2 exact reserved $flagd context matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn bounded_deep_json_matches_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let context = Map::new();
    let document_at_depth = |depth: usize| {
        // The selected object and its four enclosing objects count toward
        // the input document's depth.
        let payload = format!("{}0{}", "[".repeat(depth - 5), "]".repeat(depth - 5));
        [
            r#"{"flags":{"sample":{"state":"ENABLED","defaultVariant":"on","variants":{"on":{"payload":"#,
            &payload,
            "}}}}}",
        ].concat()
    };
    for depth in [127, 128, 256, 257, 512, 513, 768, 9_999, 10_000] {
        let document = document_at_depth(depth);
        let mut oracle = oracle::Oracle::spawn(&binary, document.as_bytes()).unwrap();
        let flags =
            FlagSet::from_json(&document).unwrap_or_else(|error| panic!("depth {depth}: {error}"));
        let result = flags.resolve("sample", &context).unwrap();
        // Only the oracle's decoder and structural comparison use this stack;
        // the library loads, resolves and drops on the test runner's stack.
        stacker::grow(64 * 1024 * 1024, || oracle.compare_raw("sample", result)).unwrap();
    }
    let excessive = document_at_depth(10_001);
    let rules = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(rules.path(), &excessive).unwrap();
    let rejected = Command::new(&binary)
        .arg(rules.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("exceeded max depth"));
    assert!(matches!(
        FlagSet::from_json(excessive),
        Err(flagd_eval::LoadError::DocumentTooDeep { limit: 10_000 })
    ));
    eprintln!(
        "Selected object variants matched Go through depth 10,000; both loaders rejected 10,001"
    );
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn bounded_large_reference_expansions_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let nested = |levels, mut value| {
        for _ in 0..levels {
            value = Value::Array(vec![value]);
        }
        value
    };
    let reference = || json!({"$ref": "shared"});
    for (name, template, payload) in [
        (
            "below node limit",
            json!(vec![0; 120]),
            json!(vec![reference(); 12]),
        ),
        (
            "above node limit",
            json!(vec![0; 1_000]),
            json!(vec![reference(); 110]),
        ),
        (
            "below depth limit",
            nested(40, json!(true)),
            nested(40, reference()),
        ),
        (
            // The resolved object and the two array chains total 256 containers.
            "256-container result",
            nested(127, json!(true)),
            nested(128, reference()),
        ),
    ] {
        let document = json!({
            "$evaluators": {"shared": template},
            "flags": {"sample": {
                "state": "ENABLED", "defaultVariant": "on",
                "variants": {"on": {"payload": payload}}
            }}
        })
        .to_string();
        let mut oracle = oracle::Oracle::spawn(&binary, document.as_bytes()).unwrap();
        let flags = FlagSet::from_json(&document).unwrap_or_else(|error| panic!("{name}: {error}"));
        let context = Map::new();
        oracle
            .compare_raw("sample", flags.resolve("sample", &context).unwrap())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
    eprintln!("4 exact bounded large-reference expansion matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn empty_targeting_variant_matches_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut flags = Map::new();
    for (key, targeting, variants) in [
        (
            "plain",
            json!({"if": [true, "", null]}),
            json!({"": false, "on": true}),
        ),
        (
            "absent",
            json!({"if": [true, "", null]}),
            json!({"on": true}),
        ),
        (
            "terminal",
            json!({"resolve": [""]}),
            json!({"": false, "on": true}),
        ),
    ] {
        flags.insert(
            key.into(),
            json!({
                "state": "ENABLED", "defaultVariant": "on", "variants": variants,
                "targeting": targeting
            }),
        );
    }
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "empty targeting variant",
    );
    let context = Map::new();
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(true),
        };
        let details = request.evaluate(&snapshot.flags, &context).unwrap();
        snapshot
            .compare_with(&binary, &request, &context, &details)
            .unwrap();
        assert_eq!(
            details.error,
            (key != "plain").then_some(ErrorCode::General)
        );
        assert_eq!(details.variant, None);
    }
    eprintln!("3 exact empty targeting variant matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn typed_numeric_range_matches_strict_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let cases = [
        (
            "safe",
            json!(9_007_199_254_740_991_i64),
            Some(9_007_199_254_740_991_i64),
        ),
        (
            "boundary",
            json!(9_007_199_254_740_992_i64),
            Some(9_007_199_254_740_992_i64),
        ),
        (
            "rounded",
            json!(9_007_199_254_740_993_i64),
            Some(9_007_199_254_740_992_i64),
        ),
        (
            "negative",
            json!(-9_007_199_254_740_993_i64),
            Some(-9_007_199_254_740_992_i64),
        ),
        ("int-overflow", json!(i64::MAX), None),
    ];
    let flags: Map<_, _> = cases
        .iter()
        .map(|(key, value, _)| {
            (
                (*key).into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "value", "variants": {"value": value}
                }),
            )
        })
        .collect();
    let document = json!({"flags": flags}).to_string();
    let bytes = document.as_bytes();
    let flags = FlagSet::from_json(bytes).unwrap();
    let mut strict = oracle::Oracle::spawn(&binary, bytes).unwrap();
    let mut legacy = oracle::Oracle::spawn_with_numeric_mode(&binary, bytes, true).unwrap();
    let context = Map::new();
    for (key, original, legacy_integer) in cases {
        for (kind, oracle_kind) in [(ValueType::Integer, "Integer"), (ValueType::Float, "Float")] {
            let request = Request {
                key: key.into(),
                kind,
                fallback: json!(0),
            };
            let details = request.evaluate(&flags, &context).unwrap();
            strict.compare(&request, &context, &details).unwrap();
            assert_eq!(
                details.error,
                (key != "safe").then_some(ErrorCode::TypeMismatch)
            );
            let reply = legacy.evaluate(key, oracle_kind, &context).unwrap();
            if oracle_kind == "Integer" {
                assert_eq!(reply.value.as_i64(), legacy_integer, "{key}: {reply:?}");
                assert_eq!(
                    ErrorCode::parse(&reply.error).unwrap(),
                    legacy_integer.is_none().then_some(ErrorCode::TypeMismatch)
                );
            } else {
                assert!(reply.error.is_empty(), "{key}: {reply:?}");
                assert_eq!(reply.value.as_f64(), original.as_f64(), "{key}");
            }
        }
    }
    eprintln!(
        "10 strict numeric matches against pinned Go flagd; legacy Go behavior characterized separately"
    );
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn truth_operator_arguments_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut flags = Map::new();
    for operator in ["!", "!!"] {
        for (index, argument) in [
            json!(true),
            json!([]),
            json!([false, true]),
            json!({"var": "items"}),
            json!([true, {"unknown_operator": []}]),
        ]
        .into_iter()
        .enumerate()
        {
            flags.insert(
                format!("{operator}-{index}"),
                json!({
                    "state": "ENABLED", "variants": {"true": true, "false": false},
                    "targeting": {operator: argument}
                }),
            );
        }
    }
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "truth operators",
    );
    let context = json!({"items": [false, true]});
    let context = context.as_object().unwrap();
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
    }
    eprintln!("10 exact truth operator matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn empty_flag_set_ids_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let context = Map::new();
    for (set, flag) in [
        (json!({"flagSetId": ""}), json!({})),
        (json!({"flagSetId": "parent"}), json!({"flagSetId": ""})),
    ] {
        let document = json!({
            "metadata": set,
            "flags": {"sample": {"state": "ENABLED", "defaultVariant": "on", "variants": {"on": true}, "metadata": flag}}
        }).to_string();
        let mut oracle = oracle::Oracle::spawn(&binary, document.as_bytes()).unwrap();
        let reply = oracle.evaluate("sample", "Boolean", &context).unwrap();
        assert_eq!(reply.error, "FLAG_NOT_FOUND", "{reply:?}");
        let flags = FlagSet::from_json(&document).unwrap();
        let request = Request {
            key: "sample".into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        let details = request.evaluate(&flags, &context).unwrap();
        oracle.compare(&request, &context, &details).unwrap();
    }
    eprintln!("2 exact empty flag-set ID matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn null_flag_definitions_cannot_enable_a_named_flag() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let context = Map::new();

    let named = br#"{"flags":{"sample":null}}"#;
    let mut oracle = oracle::Oracle::spawn(&binary, named).unwrap();
    let reply = oracle.evaluate("sample", "Boolean", &context).unwrap();
    assert_eq!(reply.reason, "DEFAULT");
    assert!(reply.error.is_empty());
    assert!(matches!(
        FlagSet::from_json(named),
        Err(LoadError::InvalidState { flag }) if flag == "sample"
    ));

    let listed = br#"{"flags":[null]}"#;
    let mut oracle = oracle::Oracle::spawn(&binary, listed).unwrap();
    let flags = FlagSet::from_json(listed).unwrap();
    assert_eq!(flags.keys().len(), 0);
    let request = Request {
        key: "".into(),
        kind: ValueType::Boolean,
        fallback: json!(true),
    };
    let details = request.evaluate(&flags, &context).unwrap();
    assert_eq!(details.error, Some(ErrorCode::NotFound));
    oracle.compare(&request, &context, &details).unwrap();
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn mixed_flag_set_uuid_ordering_matches_go_contract() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let thresholds = [
        ("low", "40000000-0000-4000-8000-000000000000"),
        ("mid", "80000000-0000-4000-8000-000000000000"),
        ("high", "c0000000-0000-4000-8000-000000000000"),
    ];
    let mut definitions = Vec::new();
    for (key, id) in thresholds {
        definitions.push(json!({
            "key": key, "state": "ENABLED", "defaultVariant": "unnamed",
            "variants": {"unnamed": false}
        }));
        definitions.push(json!({
            "key": key, "state": "ENABLED", "defaultVariant": "named",
            "variants": {"named": true}, "metadata": {"flagSetId": id}
        }));
    }
    let document = json!({"flags": definitions}).to_string();
    let flags = FlagSet::from_json(&document).unwrap();
    let context = Map::new();
    let mut rust_winners = Vec::new();
    for (key, id) in thresholds {
        let first = flags.resolve(key, &context).unwrap();
        assert_eq!(flags.resolve(key, &context).unwrap(), first);
        rust_winners.push(first.value().unwrap().as_bool().unwrap());
        assert_eq!(
            flags.resolve_in(id, key, &context).unwrap().value(),
            Some(&json!(true))
        );
        assert_eq!(
            flags.resolve_in("", key, &context).unwrap().value(),
            Some(&json!(false))
        );
    }
    assert!(rust_winners.is_sorted(), "{rust_winners:?}");

    let mut midpoint_named = 0;
    for _ in 0..32 {
        let mut oracle = oracle::Oracle::spawn(&binary, document.as_bytes()).unwrap();
        let mut winners = Vec::new();
        for (key, _) in thresholds {
            let reply = oracle.evaluate(key, "Boolean", &context).unwrap();
            assert!(reply.error.is_empty(), "{reply:?}");
            let named = reply.value.as_bool().unwrap();
            assert_eq!(reply.variant, if named { "named" } else { "unnamed" });
            let repeated = oracle.evaluate(key, "Boolean", &context).unwrap();
            assert_eq!(repeated.variant, reply.variant);
            winners.push(named);
        }
        assert!(winners.is_sorted(), "{winners:?}");
        midpoint_named += usize::from(winners[1]);
    }
    eprintln!(
        "32 fresh Go processes: midpoint named set won {midpoint_named} times, unnamed won {} times; ordering and repeatability held in every process",
        32 - midpoint_named
    );
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn empty_flag_keys_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let flag = json!({"state": "ENABLED", "defaultVariant": "on", "variants": {"on": true}});
    let with_key = |key: &str| {
        let mut flag = flag.clone();
        flag["key"] = json!(key);
        flag
    };
    for collection in [
        json!({"": flag, "valid": flag}),
        json!([with_key(""), with_key("valid")]),
        json!([flag, with_key("valid")]),
    ] {
        let document = json!({"flags": collection}).to_string();
        let mut oracle = oracle::Oracle::spawn(&binary, document.as_bytes()).unwrap();
        let context = Map::new();
        let missing = oracle.evaluate("", "Boolean", &context).unwrap();
        assert_eq!(missing.error, "FLAG_NOT_FOUND", "{document}: {missing:?}");
        let flags = FlagSet::from_json(&document).unwrap();
        let request = Request {
            key: "".into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        let details = request.evaluate(&flags, &context).unwrap();
        oracle.compare(&request, &context, &details).unwrap();
        oracle
            .compare_raw("valid", flags.resolve("valid", &context).unwrap())
            .unwrap();
        assert_eq!(flags.keys().collect::<Vec<_>>(), ["valid"]);
    }
    eprintln!("3 exact empty flag key load and lookup matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn empty_flag_collections_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let context = Map::new();
    let request = Request {
        key: "absent".into(),
        kind: ValueType::Boolean,
        fallback: json!(false),
    };
    let missing = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(missing.path(), "{}").unwrap();
    let rejected = Command::new(&binary)
        .arg(missing.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(FlagSet::from_json("{}").is_err());
    for document in [r#"{"flags":null}"#, r#"{"flags":[]}"#, r#"{"flags":{}}"#] {
        let mut oracle = oracle::Oracle::spawn(&binary, document.as_bytes()).unwrap();
        let reply = oracle.evaluate("absent", "Boolean", &context).unwrap();
        assert_eq!(reply.error, "FLAG_NOT_FOUND", "{document}");
        let flags =
            FlagSet::from_json(document).unwrap_or_else(|error| panic!("{document}: {error}"));
        assert_eq!(flags.keys().len(), 0);
        let details = request.evaluate(&flags, &context).unwrap();
        oracle.compare(&request, &context, &details).unwrap();
    }
    eprintln!(
        "3 exact empty flag collection matches; both loaders rejected an omitted flags field"
    );
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn invalid_states_are_rejected_even_when_go_serves_the_variant() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let context = Map::new();
    for bytes in [
        br#"{"flags":{"sample":{"defaultVariant":"on","variants":{"on":true}}}}"#.as_slice(),
        br#"{"flags":{"sample":{"state":null,"defaultVariant":"on","variants":{"on":true}}}}"#,
        br#"{"flags":{"sample":{"state":"DISABELD","defaultVariant":"on","variants":{"on":true}}}}"#,
    ] {
        let mut oracle = oracle::Oracle::spawn(&binary, bytes).unwrap();
        let reply = oracle.evaluate("sample", "Raw", &context).unwrap();
        assert_eq!(reply.value, json!(true), "{reply:?}");
        assert_eq!(reply.reason, "STATIC");
        assert!(reply.error.is_empty());
        assert!(matches!(
            FlagSet::from_json(bytes),
            Err(LoadError::InvalidState { flag }) if flag == "sample"
        ));
    }
    eprintln!("Rust rejects missing, null, and misspelled states that Go treats as enabled");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn null_variants_without_default_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let bytes = br#"{"flags":{"sample":{"state":"ENABLED","variants":null}}}"#;
    let context = Map::new();
    let mut oracle = oracle::Oracle::spawn(&binary, bytes).unwrap();
    let reply = oracle.evaluate("sample", "Boolean", &context).unwrap();
    assert!(reply.error.is_empty(), "{reply:?}");
    assert_eq!(reply.reason, "DEFAULT");
    assert!(reply.variant.is_empty());
    let flags = FlagSet::from_json(bytes).unwrap();
    let request = Request {
        key: "sample".into(),
        kind: ValueType::Boolean,
        fallback: json!(true),
    };
    let details = request.evaluate(&flags, &context).unwrap();
    oracle.compare(&request, &context, &details).unwrap();
    eprintln!("Exact null variants load and fallback match against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn large_targeting_numbers_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let variants: Map<_, _> = (0..64)
        .map(|index| (format!("bucket-{index}"), json!(index.to_string())))
        .collect();
    let buckets: Vec<_> = variants.keys().map(|name| json!([name, 1])).collect();
    for (index, (exact, rounded)) in [
        (
            json!(9_007_199_254_740_993_u64),
            json!(9_007_199_254_740_992_u64),
        ),
        (
            json!(-9_007_199_254_740_995_i64),
            json!(-9_007_199_254_740_996_i64),
        ),
        (json!(u64::MAX), json!(18_446_744_073_709_551_616_f64)),
    ]
    .into_iter()
    .enumerate()
    {
        let mut flags = Map::new();
        let lookup = format!("lookup-{index}");
        flags.insert(
            lookup.clone(),
            json!({
                "state": "ENABLED", "defaultVariant": "different",
                "variants": {"equal": "equal", "different": "different"},
                "targeting": {"if": [{"===": [{"var": "n"}, exact]}, "equal", "different"]}
            }),
        );
        let seeds = [
            ("literal", exact.clone()),
            ("context", json!({"var": "n"})),
            ("nested-context", json!({"var": "nested"})),
        ];
        for (kind, seed) in seeds {
            let mut args = vec![seed];
            args.extend(buckets.iter().cloned());
            flags.insert(
                format!("{kind}-{index}"),
                json!({
                    "state": "ENABLED", "defaultVariant": "bucket-0",
                    "variants": variants, "targeting": {"fractional": args}
                }),
            );
        }
        let snapshot = Snapshot::load(
            json!({"flags": flags}).to_string().into_bytes(),
            "large targeting numbers",
        );
        let mut nested_variant = None;
        for number in [exact, rounded] {
            let context = json!({"n": number, "nested": {"number": number}});
            let context = context.as_object().unwrap();
            let evaluate = |key: String| {
                let request = Request {
                    key,
                    kind: ValueType::String,
                    fallback: json!("fallback"),
                };
                let details = request.evaluate(&snapshot.flags, context).unwrap();
                snapshot
                    .compare_with(&binary, &request, context, &details)
                    .unwrap();
                details
            };
            assert_eq!(evaluate(lookup.clone()).value, "equal");
            let literal = evaluate(format!("literal-{index}"));
            assert_eq!(
                evaluate(format!("context-{index}")).variant,
                literal.variant,
                "{context:?}"
            );
            let nested = evaluate(format!("nested-context-{index}")).variant.unwrap();
            if let Some(expected) = &nested_variant {
                assert_eq!(&nested, expected, "{context:?}");
            }
            nested_variant = Some(nested);
        }
    }
    eprintln!("24 exact large-number targeting and rollout matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn null_metadata_maps_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    for (set, flag, expected) in [
        (Value::Null, json!({"local": true}), json!({"local": true})),
        (
            json!({"inherited": false}),
            Value::Null,
            json!({"inherited": false}),
        ),
        (Value::Null, Value::Null, json!({})),
    ] {
        let document = json!({
            "metadata": set,
            "flags": {"sample": {
                "state": "ENABLED", "defaultVariant": "on",
                "variants": {"on": true}, "metadata": flag
            }}
        })
        .to_string();
        let mut oracle = oracle::Oracle::spawn(&binary, document.as_bytes()).unwrap();
        let reply = oracle.evaluate("sample", "Raw", &Map::new()).unwrap();
        assert!(reply.error.is_empty(), "{reply:?}");
        let flags = FlagSet::from_json(&document).unwrap();
        let result = flags.resolve("sample", &Map::new()).unwrap();
        assert_eq!(json!(result.metadata), expected);
        oracle.compare_raw("sample", result).unwrap();
    }
    eprintln!("3 exact null metadata map matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn compound_targeting_results_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let cases = [
        ("integral-float", json!([{"/": [2, 1]}]), Some("[2]")),
        ("exponent", json!([0.0000001]), Some("[1e-7]")),
        (
            "nested-object",
            json!({"var": "object"}),
            Some("{a:2,z:[1e-7]}"),
        ),
        ("nonfinite", json!([{"var": "tag"}, {"/": [1, 0]}]), None),
    ];
    let flags: Map<_, _> = cases
        .iter()
        .map(|(key, rule, variant)| {
            (
                (*key).into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "off",
                    "variants": {"off": false, (variant.unwrap_or("[tag,null]")): true},
                    "targeting": rule
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "compound targeting results",
    );
    let context = json!({"object": {"z": [0.0000001], "a": 2.0}, "tag": "tag"});
    let context = context.as_object().unwrap();
    for (key, _, variant) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        assert_eq!(details.variant.as_deref(), variant);
        assert_eq!(details.error, variant.is_none().then_some(ErrorCode::Parse));
    }
    eprintln!("4 exact compound targeting result matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn empty_evaluator_load_matches_go() {
    let binary = std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE");
    for (evaluator, rejected) in [
        ("{}", true),
        ("[]", true),
        ("0", true),
        ("null", false),
        ("{ }", false),
    ] {
        let document = format!(r#"{{"$evaluators":{{"sample":{evaluator}}},"flags":{{}}}}"#);
        let rules = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(rules.path(), &document).unwrap();
        let output = Command::new(&binary)
            .arg(rules.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            !output.status.success(),
            rejected,
            "{evaluator}: {:?}",
            output
        );
        let loaded = FlagSet::from_json(document);
        assert_eq!(loaded.is_err(), rejected, "{evaluator}: {loaded:?}");
    }
    eprintln!("5 exact shared evaluator load outcomes against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn null_flag_metadata_override_matches_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let bytes = br#"{
        "metadata": { "owner": "set", "keep": false, "setNull": null },
        "flags": { "sample": {
            "state": "ENABLED", "defaultVariant": "on", "variants": { "on": true },
            "metadata": { "owner": null, "flagNull": null, "local": "flag" }
        } }
    }"#;
    let flags = FlagSet::from_json(bytes).unwrap();
    let result = flags.resolve("sample", &Map::new()).unwrap();
    assert_eq!(
        json!(result.metadata),
        json!({"keep": false, "local": "flag"})
    );
    oracle::Oracle::spawn(&binary, bytes)
        .unwrap()
        .compare_raw("sample", result)
        .unwrap();
    eprintln!("Exact null metadata override match against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn non_array_iteration_arguments_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut flags = Map::new();
    for operator in ["all", "some", "none", "map", "filter"] {
        for (kind, argument) in [("scalar", json!(true)), ("object", json!({"var": "items"}))] {
            flags.insert(
                format!("{operator}-{kind}"),
                json!({
                    "state": "ENABLED", "defaultVariant": "off",
                    "variants": { "on": true, "off": false },
                    "targeting": { "if": [
                        { "var": "evaluate" }, { operator: argument }, "on"
                    ] }
                }),
            );
        }
    }
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "non-array iteration arguments",
    );
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        for evaluate in [false, true] {
            let context = json!({"items": [[true], {"var": ""}], "evaluate": evaluate});
            let context = context.as_object().unwrap();
            let details = request.evaluate(&snapshot.flags, context).unwrap();
            snapshot
                .compare_with(&binary, &request, context, &details)
                .unwrap();
            assert_eq!(details.error, evaluate.then_some(ErrorCode::Parse), "{key}");
            assert_eq!(details.value, json!(!evaluate), "{key}");
        }
    }
    eprintln!("20 exact non-array iteration argument matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn chained_evaluator_references_characterize_go_ordering() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let bytes = br#"{
        "$evaluators": { "alias": {"$ref":"leaf"}, "leaf": { "if": [true, "on", null] } },
        "flags": {
            "chained": { "state": "ENABLED", "defaultVariant": "off",
                "variants": { "on": true, "off": false }, "targeting": { "$ref": "alias" } },
            "direct": { "state": "ENABLED", "defaultVariant": "off",
                "variants": { "on": true, "off": false }, "targeting": { "$ref": "leaf" } }
        }
    }"#;
    let flags = FlagSet::from_json(bytes).unwrap();
    let context = Map::new();
    let mut resolved = 0;
    let mut unresolved = 0;
    for _ in 0..32 {
        let mut oracle = oracle::Oracle::spawn(&binary, bytes).unwrap();
        oracle
            .compare_raw("direct", flags.resolve("direct", &context).unwrap())
            .unwrap();
        let reply = oracle.evaluate("chained", "Boolean", &context).unwrap();
        match (
            reply.error.as_str(),
            reply.variant.as_str(),
            reply.reason.as_str(),
        ) {
            ("", "on", "TARGETING_MATCH") if reply.value == json!(true) => resolved += 1,
            ("PARSE_ERROR", "", "ERROR") => unresolved += 1,
            _ => panic!("unexpected chained-reference outcome: {reply:?}"),
        }
    }
    // Don't require both outcomes on every run: Go randomizes the pass order.
    eprintln!(
        "32 fresh Go processes: chained reference resolved {resolved} times, parse error {unresolved} times; direct reference matched every time"
    );
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn evaluator_references_expand_before_metadata_validation() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let bytes = br#"{
        "$evaluators": {
            "template": { "var": "example" },
            "label": "example",
            "wholeFlag": {
                "state": "ENABLED", "defaultVariant": "value",
                "variants": { "value": true }
            }
        },
        "metadata": { "setTemplate": { "$ref": "label" } },
        "flags": { "whole": { "$ref": "wholeFlag" }, "object": {
            "state": "ENABLED", "defaultVariant": "value",
            "metadata": { "flagTemplate": { "$ref": "label" } },
            "variants": { "value": { "items": [{ "$ref": "template" }, { "$ref": "missing" }] } }
        } }
    }"#;
    let flags = FlagSet::from_json(bytes).unwrap();
    let mut oracle = oracle::Oracle::spawn(&binary, bytes).unwrap();
    oracle
        .compare_raw("whole", flags.resolve("whole", &Map::new()).unwrap())
        .unwrap();
    oracle
        .compare_raw("object", flags.resolve("object", &Map::new()).unwrap())
        .unwrap();
    let invalid = br#"{
        "$evaluators": { "template": { "var": "example" } },
        "metadata": { "setTemplate": { "$ref": "template" } },
        "flags": { "sample": { "state": "ENABLED", "defaultVariant": "on", "variants": { "on": true } } }
    }"#;
    let mut oracle = oracle::Oracle::spawn(&binary, invalid).unwrap();
    let reply = oracle.evaluate("sample", "Raw", &Map::new()).unwrap();
    assert!(reply.error.is_empty(), "{reply:?}");
    assert_eq!(reply.value, json!(true));
    assert!(matches!(
        FlagSet::from_json(invalid),
        Err(LoadError::InvalidMetadata { flag: None, key }) if key == "setTemplate"
    ));
    eprintln!("Raw variants and scalar metadata references match Go; Rust rejects object metadata");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn unresolved_evaluator_references_are_lazy() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let snapshot = Snapshot::load(
        br#"{
          "$evaluators": { "recursive": { "$ref": "recursive" } },
          "flags": {
            "missing": {
              "state": "ENABLED", "defaultVariant": "off",
              "variants": { "on": true, "off": false },
              "targeting": { "if": [{ "var": "useReference" }, { "$ref": "missing" }, "on"] }
            },
            "recursive": {
              "state": "ENABLED", "defaultVariant": "off",
              "variants": { "on": true, "off": false },
              "targeting": { "if": [{ "var": "useReference" }, { "$ref": "recursive" }, "on"] }
            }
          }
        }"#
        .to_vec(),
        "unresolved evaluator references",
    );
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        for use_reference in [false, true] {
            let context = Map::from_iter([("useReference".into(), json!(use_reference))]);
            let details = request.evaluate(&snapshot.flags, &context).unwrap();
            snapshot
                .compare_with(&binary, &request, &context, &details)
                .unwrap();
            assert_eq!(details.error, use_reference.then_some(ErrorCode::Parse));
            assert_eq!(details.value, json!(!use_reference));
        }
    }
    eprintln!("4 exact unresolved-reference branch matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn merge_arguments_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let cases = [
        ("number", json!(7), "[7]"),
        ("boolean", json!(false), "[false]"),
        ("string", json!("hello"), "[hello]"),
        ("computed-scalar", json!({"var": "input"}), "[7]"),
        ("computed-array", json!({"var": "array"}), "[1,[2],3]"),
        (
            "flatten-once",
            json!([[1, [2]], 3, [4], null]),
            "[1,[2],3,4,null]",
        ),
        ("empty", json!([]), "[]"),
        ("null", json!(null), ""),
        ("object", json!({"var": "object"}), ""),
    ];
    let flags: Map<_, _> = cases
        .iter()
        .map(|(key, argument, variant)| {
            (
                (*key).into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "fallback",
                    "variants": { "fallback": "fallback", (*variant): "merged" },
                    "targeting": { "merge": argument }
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "merge arguments",
    );
    let context = json!({"input": 7, "array": [[1, [2]], 3], "object": {"x": 1}});
    let context = context.as_object().unwrap();
    for (key, _, variant) in cases {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("fallback"),
        };
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        if variant.is_empty() {
            assert_eq!(details.error, Some(ErrorCode::Parse), "{key}");
        } else {
            assert_eq!(details.variant.as_deref(), Some(variant), "{key}");
        }
    }
    eprintln!("9 exact merge argument matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn raw_large_integers_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let bytes = br#"{
        "metadata": { "large": 9007199254740993 },
        "flags": {
            "positive": { "state": "ENABLED", "defaultVariant": "value",
                "variants": { "value": 9007199254740993 } },
            "negative": { "state": "ENABLED", "defaultVariant": "value",
                "variants": { "value": -9007199254740993 } },
            "nested": { "state": "ENABLED", "defaultVariant": "value",
                "metadata": { "largestSigned": 9223372036854775807 },
                "variants": { "value": { "values": [9007199254740991, 9007199254740995,
                    9223372036854775807, 18446744073709551615] } } }
        }
    }"#;
    let flags = FlagSet::from_json(bytes).unwrap();
    let mut oracle = oracle::Oracle::spawn(&binary, bytes).unwrap();
    for key in flags.keys() {
        let actual = flags.resolve(key, &Map::new()).unwrap();
        oracle.compare_raw(key, actual).unwrap();
    }
    eprintln!("3 exact raw large-integer matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn missing_quantifier_predicates_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let flags: Map<_, _> = ["all", "some", "none"]
        .into_iter()
        .map(|operator| {
            (
                operator.into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "off",
                    "variants": { "on": true, "off": false },
                    "targeting": { "if": [{ operator: [{ "var": "items" }] }, "on", "off"] }
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "missing quantifier predicates",
    );
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        for (items, nonempty) in [(json!([]), false), (json!([1]), true)] {
            let context = json!({ "items": items });
            let context = context.as_object().unwrap();
            let details = request.evaluate(&snapshot.flags, context).unwrap();
            snapshot
                .compare_with(&binary, &request, context, &details)
                .unwrap();
            assert_eq!(
                details.error,
                nonempty.then_some(ErrorCode::Parse),
                "{key}: {context:?}"
            );
            if !nonempty {
                assert_eq!(details.value, json!(key == "none"), "{key}");
            }
        }
    }
    eprintln!("6 exact missing quantifier predicate matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn short_map_and_filter_arguments_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut flags = Map::new();
    for operator in ["map", "filter"] {
        for args in [json!([]), json!([{ "unknown_operator": [] }])] {
            let arity = args.as_array().unwrap().len();
            flags.insert(
                format!("{operator}-{arity}"),
                json!({
                    "state": "ENABLED", "defaultVariant": "fallback",
                    "variants": { "[]": "empty array", "fallback": "fallback" },
                    "targeting": { operator: args }
                }),
            );
        }
    }
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "short map and filter arguments",
    );
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("fallback"),
        };
        let context = Map::new();
        let details = request.evaluate(&snapshot.flags, &context).unwrap();
        snapshot
            .compare_with(&binary, &request, &context, &details)
            .unwrap();
        assert_eq!(details.variant.as_deref(), Some("[]"), "{key}");
    }
    eprintln!("4 exact short map/filter argument matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn extra_iteration_arguments_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let flags: Map<_, _> = ["map", "filter", "all", "some", "none"].into_iter().map(|operator| (operator.into(), json!({
        "state": "ENABLED", "defaultVariant": "off",
        "variants": { "on": true, "off": false },
        "targeting": { "if": [
            { operator: [{ "var": "items" }, { "var": "" }, { "unknown_operator": [] }] },
            "on", "off"
        ] }
    }))).collect();
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "extra iteration arguments",
    );
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        for (items, nonempty) in [(json!([]), false), (json!([1]), true)] {
            let context = json!({ "items": items });
            let context = context.as_object().unwrap();
            let details = request.evaluate(&snapshot.flags, context).unwrap();
            snapshot
                .compare_with(&binary, &request, context, &details)
                .unwrap();
            assert_eq!(details.error, None, "{key}: {context:?}");
            assert_eq!(
                details.value,
                json!(nonempty != (key == "none")),
                "{key}: {context:?}"
            );
        }
    }
    eprintln!("10 exact extra iteration argument matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn scalar_quantifier_predicates_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut flags = Map::new();
    for operator in ["all", "some", "none"] {
        for predicate in [true, false] {
            flags.insert(
                format!("{operator}-{predicate}"),
                json!({
                    "state": "ENABLED", "defaultVariant": "off",
                    "variants": { "on": true, "off": false },
                    "targeting": { "if": [
                        { operator: [{ "var": "items" }, predicate] }, "on", "off"
                    ] }
                }),
            );
        }
    }
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "scalar quantifier predicates",
    );
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        for (items, expected_error) in [(json!([]), None), (json!([1]), Some(ErrorCode::Parse))] {
            let context = json!({ "items": items });
            let context = context.as_object().unwrap();
            let details = request.evaluate(&snapshot.flags, context).unwrap();
            snapshot
                .compare_with(&binary, &request, context, &details)
                .unwrap();
            assert_eq!(details.error, expected_error, "{key}: {context:?}");
            if expected_error.is_none() {
                assert_eq!(
                    details.value,
                    json!(key.starts_with("none-")),
                    "{key}: {context:?}"
                );
            }
        }
    }
    eprintln!("12 exact scalar quantifier predicate matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn filter_and_quantifier_source_types_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let operators = ["filter", "all", "some", "none"];
    let flags: Map<_, _> = operators.into_iter().map(|operator| (operator.into(), json!({
        "state": "ENABLED", "defaultVariant": "off",
        "variants": { "on": true, "off": false },
        "targeting": { "if": [{ operator: [{ "var": "items" }, { "var": "" }] }, "on", "off"] }
    }))).collect();
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "filter and quantifier source types",
    );
    for operator in operators {
        let request = Request {
            key: operator.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        for (items, non_array, truthy) in [
            (json!({"one": 1}), true, true),
            (json!({}), true, false),
            (json!(false), true, false),
            (json!(1), true, true),
            (json!(null), false, false),
            (json!([]), false, false),
            (json!([1]), false, true),
        ] {
            let context = json!({ "items": items });
            let context = context.as_object().unwrap();
            let details = request.evaluate(&snapshot.flags, context).unwrap();
            snapshot
                .compare_with(&binary, &request, context, &details)
                .unwrap();
            let expected_error =
                (non_array && (truthy || operator == "filter")).then_some(ErrorCode::Parse);
            assert_eq!(details.error, expected_error, "{operator}: {context:?}");
            if expected_error.is_none() {
                assert_eq!(
                    details.value,
                    json!(truthy != (operator == "none")),
                    "{operator}: {context:?}"
                );
            }
        }
    }
    eprintln!("28 exact filter and quantifier source type matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn map_source_types_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let snapshot = Snapshot::load(
        json!({ "flags": { "mapped": {
            "state": "ENABLED", "defaultVariant": "off",
            "variants": { "on": true, "off": false },
            "targeting": { "if": [
                { "map": [{ "var": "items" }, { "var": "" }] }, "on", "off"
            ] }
        } } })
        .to_string()
        .into_bytes(),
        "map source types",
    );
    let request = Request {
        key: "mapped".into(),
        kind: ValueType::Boolean,
        fallback: json!(false),
    };
    for (items, error, value) in [
        (json!({"one": 1}), Some(ErrorCode::Parse), false),
        (json!({}), Some(ErrorCode::Parse), false),
        (json!(false), Some(ErrorCode::Parse), false),
        (json!(null), None, false),
        (json!([]), None, false),
        (json!([1]), None, true),
    ] {
        let context = json!({ "items": items });
        let context = context.as_object().unwrap();
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        assert_eq!(details.error, error, "{context:?}");
        assert_eq!(details.value, json!(value), "{context:?}");
    }
    eprintln!("6 exact map source type matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn malformed_reduce_arguments_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let rules = [
        ("number", json!({ "reduce": 7 }), true),
        ("null", json!({ "reduce": null }), true),
        ("object", json!({ "reduce": { "var": "items" } }), true),
        (
            "unreachable",
            json!({ "if": [true, "on", { "reduce": 7 }] }),
            false,
        ),
    ];
    let flags: Map<_, _> = rules
        .iter()
        .map(|(key, targeting, _)| {
            (
                (*key).into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "off",
                    "variants": { "on": true, "off": false },
                    "targeting": targeting
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "malformed reduce arguments",
    );
    let context = json!({ "items": [[1], { "var": "current" }, 0] });
    let context = context.as_object().unwrap();
    for (key, _, malformed) in rules {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        assert_eq!(
            details.error,
            malformed.then_some(ErrorCode::Parse),
            "{key}"
        );
    }
    eprintln!("4 exact malformed-reduce matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn iteration_over_literal_arrays_matches_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    // `{"var":"payload"}` is an input record here, not an expression.
    // Bind payload so accidentally evaluating it yields a distinguishable result.
    let rows = json!([{ "var": "payload" }]);
    let field_is_literal = json!({ "===": [{ "var": "var" }, "payload"] });
    let rules = [
        (
            "map",
            json!({ "in": ["payload", { "map": [rows, { "var": "var" }] }] }),
        ),
        ("filter", json!({ "filter": [rows, field_is_literal] })),
        ("some", json!({ "some": [rows, field_is_literal] })),
        ("all", json!({ "all": [rows, field_is_literal] })),
        ("none", json!({ "!": { "none": [rows, field_is_literal] } })),
    ];
    let flags: Map<_, _> = rules
        .into_iter()
        .map(|(key, rule)| {
            (
                key.into(),
                json!({
                    "state": "ENABLED", "defaultVariant": "no",
                    "variants": { "yes": true, "no": false },
                    "targeting": { "if": [rule, "yes", "no"] }
                }),
            )
        })
        .collect();
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "literal iteration inputs",
    );
    let context = json!({ "payload": "computed" });
    let context = context.as_object().unwrap();
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        let details = request.evaluate(&snapshot.flags, context).unwrap();
        snapshot
            .compare_with(&binary, &request, context, &details)
            .unwrap();
        assert_eq!(
            details.value,
            json!(true),
            "{key} should use the literal row"
        );
    }
    eprintln!("5 exact literal-array iteration matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn duplicate_keys_match_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let flag = |key: &str, id: Option<&str>, enabled: bool| {
        let metadata = match id {
            Some(id) => json!({ "flagSetId": id }),
            None => json!({}),
        };
        json!({
            "key": key, "state": "ENABLED", "defaultVariant": if enabled { "on" } else { "off" },
            "variants": { "on": true, "off": false }, "metadata": metadata
        })
    };
    let flags = [
        flag("named-forward", Some("alpha"), true),
        flag("named-forward", Some("zulu"), false),
        flag("named-reverse", Some("zulu"), false),
        flag("named-reverse", Some("alpha"), true),
        flag("mixed-named-wins", None, true),
        flag("mixed-named-wins", Some("zulu"), false),
        flag("mixed-unnamed-wins", Some("!early"), true),
        flag("mixed-unnamed-wins", None, false),
    ];
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "duplicate flag keys",
    );
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(true),
        };
        let context = Map::new();
        let details = request.evaluate(&snapshot.flags, &context).unwrap();
        snapshot
            .compare_with(&binary, &request, &context, &details)
            .unwrap();
    }
    eprintln!("4 exact unscoped duplicate-key matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn reduce_dialect_matches_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut flags = Map::new();
    for (key, initial, body) in [
        (
            "number-type",
            json!(0),
            json!({"if": [
                {"==": [{"var": "valueType"}, "number"]}, 1, 0
            ]}),
        ),
        ("string-type", json!(""), json!({"var": "valueType"})),
        (
            "bool-type",
            json!(false),
            json!({"if": [
                {"==": [{"var": "valueType"}, "bool"]}, "truthy", ""
            ]}),
        ),
        (
            "skip-null",
            json!(0),
            json!({"+": [{"var": "accumulator"}, 1]}),
        ),
        (
            "null-does-not-run-body",
            json!(0),
            json!({"+": [{"var": "accumulator"}, {"var": "current"}]}),
        ),
        ("numeric-coercion", json!(0), json!({"var": "current"})),
        (
            "nested-scope",
            json!(0),
            json!({"if": [
                {"some": [[1], {"==": [{"var": "valueType"}, "number"]}]}, 1, 0
            ]}),
        ),
    ] {
        flags.insert(key.into(), json!({
            "state": "ENABLED", "defaultVariant": "fallback",
            "variants": {"fallback": "fallback", "0": "0", "1": "1", "2": "2", "3": "3",
                "string": "string", "true": "true", "false": "false", "truthy": "truthy", "02": "02"},
            "targeting": {"reduce": [{"var": "items"}, body, initial]}
        }));
    }
    let snapshot = Snapshot::load(
        json!({"flags": flags}).to_string().into_bytes(),
        "reduce dialect",
    );
    let inputs = [
        json!([1]),
        json!([null, 1, null]),
        json!([null]),
        json!([]),
        json!(["02"]),
        json!(null),
        json!({"not": "an array"}),
    ];
    let mut failures = Vec::new();
    let mut count = 0;
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::String,
            fallback: json!("fallback"),
        };
        for items in &inputs {
            let context = json!({"items": items});
            let context = context.as_object().unwrap();
            let details = request.evaluate(&snapshot.flags, context).unwrap();
            if let Err(failure) = snapshot.compare_with(&binary, &request, context, &details) {
                failures.push(failure);
            }
            count += 1;
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {count} reduce mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{count} exact reduce matches against pinned Go flagd");
}

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn comparison_dialect_matches_go() {
    let binary = PathBuf::from(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"));
    let mut flags = Map::new();
    for operator in ["==", "!=", "===", "!==", "<", "<=", ">", ">="] {
        flags.insert(operator.into(), json!({
            "state": "ENABLED", "defaultVariant": "no",
            "variants": { "yes": true, "no": false },
            "targeting": { "if": [{ operator: [{ "var": "left" }, { "var": "right" }] }, "yes", "no"] }
        }));
    }
    let snapshot = Snapshot::load(
        json!({ "flags": flags }).to_string().into_bytes(),
        "comparison dialect",
    );
    let inputs = [
        json!(null),
        json!(false),
        json!(true),
        json!(0),
        json!(1),
        json!(1.5),
        json!(""),
        json!(" "),
        json!("0"),
        json!("1"),
        json!("01"),
        json!(" 1"),
        json!("red"),
        json!([]),
        json!([1]),
        json!({}),
        json!({"x":1}),
    ];
    let mut failures = Vec::new();
    let mut count = 0;
    for key in snapshot.flags.keys() {
        let request = Request {
            key: key.into(),
            kind: ValueType::Boolean,
            fallback: json!(false),
        };
        for left in &inputs {
            for right in &inputs {
                let context = json!({ "left": left, "right": right });
                let context = context.as_object().unwrap();
                let details = request.evaluate(&snapshot.flags, context).unwrap();
                if let Err(failure) = snapshot.compare_with(&binary, &request, context, &details) {
                    failures.push(failure);
                }
                count += 1;
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {count} comparison mismatches:\n{}",
        failures.len(),
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    eprintln!("{count} exact comparison matches against pinned Go flagd");
}
