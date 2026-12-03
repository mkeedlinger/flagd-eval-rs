mod operators;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::LazyLock;

use datalogic_rs::{DataValue, Engine, EvaluationConfig, Logic, TruthyEvaluator, bumpalo::Bump};
use serde_json::{Value, json};

use crate::{Context, Metadata, Reason};

static ENGINE: LazyLock<Engine> = LazyLock::new(|| {
    let mut builder = Engine::builder()
        // The Go evaluator treats NaN as truthy (`value != 0`).
        .with_config(EvaluationConfig::default().with_truthy_evaluator(TruthyEvaluator::Python))
        // Cargo feature unification must not substitute the dependency's own
        // optional flagd operators for the ones registered here.
        .with_families([])
        .add_operator("starts_with", operators::StringComparison::StartsWith)
        .add_operator("ends_with", operators::StringComparison::EndsWith)
        .add_operator("sem_ver", operators::Semver)
        .add_operator("fractional", operators::Fractional)
        .add_operator("resolve", operators::Resolve)
        .add_operator("flagd:literal", operators::Literal)
        .add_operator("flagd:in", operators::In)
        .add_operator("flagd:var", operators::Var)
        .add_operator("flagd:cat", operators::Cat)
        .add_operator("flagd:substr", operators::Substr)
        .add_operator("flagd:merge", operators::Merge)
        .add_operator("flagd:not", operators::Truth::Not)
        .add_operator("flagd:bool", operators::Truth::Bool)
        .add_operator("flagd:missing", operators::Missing::All)
        .add_operator("flagd:missing_some", operators::Missing::Some)
        .add_operator("flagd:invalid_arguments", operators::InvalidArguments)
        .add_operator("flagd:reduce_frame", operators::ReduceFrame)
        .add_operator("flagd:reduce_initial", operators::ReduceInitial)
        .add_operator("flagd:array_source", operators::ArraySource::Strict)
        .add_operator(
            "flagd:quantifier_source",
            operators::ArraySource::FalsyIsEmpty,
        )
        .add_operator("flagd:reduce_step", operators::ReduceStep)
        .add_operator("set", operators::Set)
        .add_operator("contains_all", operators::Contains::All)
        .add_operator("contains_any", operators::Contains::Any)
        .add_operator("contains_none", operators::Contains::None);
    for (_, adapter, operation) in operators::Compare::OPERATORS {
        builder = builder.add_operator(adapter, operation);
    }
    for (_, adapter, operation) in operators::Arithmetic::OPERATORS {
        builder = builder.add_operator(adapter, operation);
    }
    builder.build()
});

#[derive(Default)]
pub(super) struct Selection {
    pub explicit_resolve: bool,
    pub variant: Option<String>,
    pub reason: Option<Reason>,
    pub metadata: Metadata,
}

// Flagd rules work on JSON values. Associate terminal operator results with
// the identity of an arena value, so JSON literals and context cannot forge one.
scoped_tls::scoped_thread_local!(static RESULTS: RefCell<HashMap<usize, Selection>>);

fn identity(value: &DataValue<'_>) -> Option<usize> {
    // Array construction can copy a DataValue into an element slot. The
    // backing storage survives that shallow copy, even for our empty slice.
    match value {
        DataValue::Array(entries) if entries.is_empty() => Some(entries.as_ptr().addr()),
        _ => None,
    }
}

fn is_selection(value: &DataValue<'_>) -> bool {
    identity(value).is_some_and(|id| RESULTS.with(|results| results.borrow().contains_key(&id)))
}

pub(super) fn compile(mut rule: Value) -> Result<Logic, String> {
    adapt_arguments(&mut rule, 0, &mut Vec::new());
    ENGINE.compile(&rule).map_err(|error| error.to_string())
}

// DataLogic spreads an argument array and treats a scalar as one argument.
// Go's custom operators inspect the evaluated argument value itself.
fn adapt_arguments(rule: &mut Value, depth: usize, bindings: &mut Vec<usize>) {
    match rule {
        Value::Array(children) => {
            for child in children {
                adapt_arguments(child, depth, bindings);
            }
        }
        Value::Object(object) if object.len() == 1 => {
            let (name, argument) = object.iter_mut().next().expect("one operator");
            match (name.as_str(), &mut *argument) {
                ("reduce", Value::Array(args)) => {
                    *rule = adapt_reduce(args, depth, bindings);
                    return;
                }
                ("reduce", _) => {
                    *rule =
                        json!({ "flagd:invalid_arguments": ["reduce requires an argument array"] });
                    return;
                }
                ("all" | "none" | "some" | "filter" | "map", Value::Array(args)) => {
                    let quantifier = matches!(name.as_str(), "all" | "none" | "some");
                    if !quantifier && args.len() < 2 {
                        // Go returns an empty array before evaluating the source.
                        *rule = json!([]);
                        return;
                    }
                    // Go reads only the source and body.
                    args.truncate(2);
                    if quantifier && args.len() == 1 {
                        // Let the iterator short-circuit on empty input before
                        // reporting the missing predicate as invalid.
                        args.push(Value::Null);
                    }
                    if let Some(source) = args.first_mut() {
                        adapt_iteration_source(source, depth, bindings);
                        let check = if quantifier {
                            "flagd:quantifier_source"
                        } else {
                            "flagd:array_source"
                        };
                        *source = json!({ check: [source.take()] });
                    }
                    if let Some(body) = args.get_mut(1) {
                        if quantifier && !body.is_object() {
                            // Go only evaluates the predicate if the source has items.
                            *body = json!({ "flagd:invalid_arguments": ["quantifier predicate must be an object"] });
                            return;
                        }
                        let inherits_outer = quantifier || name == "filter";
                        if inherits_outer {
                            bindings.push(depth);
                        }
                        adapt_arguments(body, depth + 1, bindings);
                        if inherits_outer {
                            bindings.pop();
                        }
                    }
                    return;
                }
                _ => adapt_arguments(argument, depth, bindings),
            }
            let name = match name.as_str() {
                "in" => "flagd:in",
                "var" => "flagd:var",
                "cat" => "flagd:cat",
                "substr" => "flagd:substr",
                "merge" => "flagd:merge",
                "!" => "flagd:not",
                "!!" => "flagd:bool",
                "missing" => "flagd:missing",
                "missing_some" => "flagd:missing_some",
                "fractional" => "fractional",
                "resolve" => "resolve",
                "sem_ver" => "sem_ver",
                "starts_with" => "starts_with",
                "ends_with" => "ends_with",
                "set" => "set",
                "contains_all" => "contains_all",
                "contains_any" => "contains_any",
                "contains_none" => "contains_none",
                "$ref" => {
                    *rule = json!({ "flagd:invalid_arguments": [
                        format!("unresolved evaluator reference {argument}")
                    ] });
                    return;
                }
                "val" => "flagd:unsupported",
                name if name.starts_with("flagd:") => "flagd:unsupported",
                name => match operators::Compare::OPERATORS
                    .iter()
                    .map(|(symbol, adapter, _)| (*symbol, *adapter))
                    .chain(
                        operators::Arithmetic::OPERATORS
                            .iter()
                            .map(|(symbol, adapter, _)| (*symbol, *adapter)),
                    )
                    .find(|(symbol, _)| *symbol == name)
                {
                    Some((_, adapter)) => adapter,
                    None => return,
                },
            };
            let argument = argument.take();
            *rule = if name == "flagd:var" {
                let current_only = argument
                    .as_str()
                    .is_some_and(|path| path.is_empty() || path.starts_with('.'));
                let mut args = vec![argument, json!({ "var": "" })];
                if !current_only {
                    args.extend(
                        bindings
                            .iter()
                            .map(|bound| json!({ "val": [[(depth - bound) * 2]] })),
                    );
                }
                json!({ name: args })
            } else if matches!(name, "fractional" | "flagd:missing" | "flagd:missing_some") {
                json!({ name: [argument, { "var": "" }] })
            } else {
                json!({ name: [argument] })
            };
        }
        Value::Object(_) => *rule = json!({ "flagd:literal": [rule.to_string()] }),
        _ => {}
    }
}

fn adapt_iteration_source(source: &mut Value, depth: usize, bindings: &mut Vec<usize>) {
    match source {
        // Go evaluates an object source as a rule, but reads an array source
        // directly. Its elements may themselves look like targeting rules.
        Value::Array(_) => *source = json!({ "flagd:literal": [source.to_string()] }),
        Value::Object(_) => adapt_arguments(source, depth, bindings),
        _ => *source = Value::Null,
    }
}

fn adapt_reduce(args: &mut [Value], depth: usize, bindings: &mut Vec<usize>) -> Value {
    let [source, body, initial, ..] = args else {
        return json!(0);
    };
    adapt_iteration_source(source, depth, bindings);
    adapt_arguments(initial, depth, bindings);
    let mut body = if body.is_object() {
        body.take()
    } else {
        json!({ "flagd:unsupported": [] })
    };
    // A singleton map supplies the Go reducer's actual context object to the
    // body, including whole-context and nested outer-scope variable reads.
    adapt_arguments(&mut body, depth + 3, bindings);
    let current = json!({ "var": "current" });
    let accumulator = json!({ "var": "accumulator" });
    // Hold the initial value and source in a singleton frame. The initial
    // value is validated first, and a null source returns zero; an empty
    // array still returns the initial value.
    json!({ "flagd:var": [0, { "map": [
        [[{ "flagd:reduce_initial": [initial.take()] }, { "flagd:array_source": [source.take()] }]],
        { "if": [
            { "===": [{ "var": "1" }, null] },
            0,
            { "reduce": [
                { "var": "1" },
                { "if": [
                    { "===": [current, null] },
                    accumulator,
                    { "flagd:reduce_step": [
                        accumulator,
                        { "map": [[{ "flagd:reduce_frame": [current, accumulator] }], body] }
                    ] }
                ] },
                { "var": "0" }
            ] }
        ] }
    ] }] })
}

pub(super) fn expand_evaluator_references(rule: &mut Value, evaluators: &Context) {
    match rule {
        Value::Object(object) => {
            if object.len() == 1
                && let Some(name) = object.get("$ref").and_then(Value::as_str)
            {
                // The provider specification requires self-contained shared
                // evaluators, so do not traverse the replacement.
                if let Some(expansion) = evaluators.get(name) {
                    *rule = expansion.clone();
                }
            } else {
                for child in object.values_mut() {
                    expand_evaluator_references(child, evaluators);
                }
            }
        }
        Value::Array(children) => {
            for child in children {
                expand_evaluator_references(child, evaluators);
            }
        }
        _ => {}
    }
}

const MAX_CONTEXT_DEPTH: usize = 128;

fn context_value_fits(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Array(items) => {
            remaining > 0
                && items
                    .iter()
                    .all(|item| context_value_fits(item, remaining - 1))
        }
        Value::Object(entries) => {
            remaining > 0
                && entries
                    .values()
                    .all(|item| context_value_fits(item, remaining - 1))
        }
        _ => true,
    }
}

pub(super) fn evaluate(
    logic: &Logic,
    key: &str,
    context: &Context,
    timestamp: i64,
) -> Result<Selection, String> {
    let mut input = Context::new();
    for (attribute, value) in context {
        if attribute == "$flagd" {
            continue;
        }
        // Validate before cloning the value or handing it to DataLogic.
        if !context_value_fits(value, MAX_CONTEXT_DEPTH) {
            return Err(format!(
                "context attribute {attribute:?} exceeds the maximum depth of {MAX_CONTEXT_DEPTH}"
            ));
        }
        input.insert(attribute.clone(), value.clone());
    }
    input.insert(
        "$flagd".into(),
        json!({ "flagKey": key, "timestamp": timestamp }),
    );
    let input = Value::Object(input);
    let arena = Bump::new();
    let results = RefCell::new(HashMap::new());
    RESULTS.set(&results, || {
        let output = ENGINE
            .evaluate(logic, &input, &arena)
            .map_err(|error| error.to_string())?;
        if let Some(selection) = identity(output).and_then(|id| results.borrow_mut().remove(&id)) {
            return Ok(selection);
        }
        let variant = (!output.is_null())
            .then(|| operators::plain_variant_key(output))
            .transpose()?;
        Ok(Selection {
            variant,
            ..Selection::default()
        })
    })
}
