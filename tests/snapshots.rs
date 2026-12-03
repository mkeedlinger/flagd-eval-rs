use flagd_eval::{Context, EvaluationError, FlagSet, LoadError, Reason};
use serde_json::{Value, json};

#[test]
fn document_depth_guard_ignores_quoted_brackets() {
    let quoted = json!(format!("\\\"{}", "[".repeat(10_001)));
    let allowed = format!(r#"{{"flags":{{}},"ignored":{quoted}}}"#);
    assert!(FlagSet::from_json(allowed).is_ok());
    let excessive = format!(
        r#"{{"flags":{{}},"ignored":{}0{}}}"#,
        "[".repeat(10_000),
        "]".repeat(10_000),
    );
    assert!(matches!(
        FlagSet::from_json(excessive),
        Err(LoadError::DocumentTooDeep { limit: 10_000 })
    ));
}

#[test]
fn deep_shared_evaluator_value_survives_loading() {
    let levels = 9_998;
    let deep = format!("{}true{}", r#"{"next":"#.repeat(levels), "}".repeat(levels));
    let document = format!(
        r#"{{
            "$evaluators": {{"nested": {deep}}},
            "flags": [{{"key": "sample", "state": "ENABLED", "defaultVariant": "v", "variants": {{"v": {{"$ref": "nested"}}}}}}]
        }}"#
    );
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let flags = FlagSet::from_json(document).unwrap();
            let result = flags.resolve("sample", &Context::new()).unwrap();
            let mut value = result.value().unwrap();
            for _ in 0..levels {
                value = value.get("next").unwrap();
            }
            assert_eq!(value, &Value::Bool(true));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn invalid_flag_state_names_the_flag_at_load_time() {
    for state in [
        None,
        Some(Value::Null),
        Some(json!("DISABELD")),
        Some(json!("disabled")),
        Some(json!(false)),
    ] {
        let mut definition = json!({"defaultVariant": "on", "variants": {"on": true}});
        if let Some(state) = state {
            definition["state"] = state;
        }
        let document = json!({"flags": {"checkout": definition}}).to_string();
        assert!(matches!(
            FlagSet::from_json(document),
            Err(LoadError::InvalidState { flag }) if flag == "checkout"
        ));
    }
    let listed = r#"{"flags":[{"key":"listed","state":"DISABELD","variants":{"on":true}}]}"#;
    assert!(matches!(
        FlagSet::from_json(listed),
        Err(LoadError::InvalidState { flag }) if flag == "listed"
    ));
}

#[test]
fn deeply_nested_metadata_is_rejected_during_loading() {
    let nested = format!("{}0{}", r#"{"next":"#.repeat(9_990), "}".repeat(9_990));
    let set = format!(r#"{{"flags":{{}},"metadata":{{"deep":{nested}}}}}"#);
    let flag = format!(
        r#"{{"flags":{{"sample":{{"state":"ENABLED","variants":{{"on":true}},"metadata":{{"deep":[{nested}]}}}}}}}}"#
    );
    for (document, expected_flag) in [(set, None), (flag, Some("sample"))] {
        assert!(matches!(
            FlagSet::from_json(document),
            Err(LoadError::InvalidMetadata { flag, key })
                if flag.as_deref() == expected_flag && key == "deep"
        ));
    }
}

#[test]
fn targeting_bounds_context_depth_before_copying_and_ignores_reserved_data() {
    let snapshot = FlagSet::from_json(
        r#"{"flags":{"sample":{
        "state":"ENABLED","defaultVariant":"off","variants":{"on":true,"off":false},
        "targeting":{"if":[{"===":[{"var":"$flagd.flagKey"},"sample"]},"on",null]}
    }}}"#,
    )
    .unwrap();
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let array_chain =
                |levels| (0..levels).fold(Value::Bool(true), |value, _| Value::Array(vec![value]));
            let mut context = Context::from_iter([("deep".into(), array_chain(128))]);
            assert!(snapshot.resolve_or("sample", &context, false).unwrap());
            for depth in [129, 10_000] {
                context.insert("deep".into(), array_chain(depth));
                let result = snapshot.resolve("sample", &context);
                let deep = context.remove("deep").unwrap();
                context.insert("$flagd".into(), deep);
                let with_reserved = snapshot.resolve_or("sample", &context, false);
                // Drop the caller-owned chain iteratively to isolate evaluator recursion.
                let mut value = context.remove("$flagd").unwrap();
                while let Value::Array(mut items) = value {
                    value = items.pop().unwrap();
                }
                assert!(matches!(
                    result,
                    Err(EvaluationError::Targeting { key, message, .. })
                        if key == "sample" && message.contains(r#"context attribute "deep""#)
                ));
                assert!(with_reserved.unwrap());
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn a_snapshot_can_be_shared_and_replaced_without_affecting_in_flight_readers() {
    use std::sync::Arc;

    let load = |value: bool| {
        let document = json!({
            "flags": {
                "sample": {
                    "state": "ENABLED",
                    "variants": { "v": value },
                    "defaultVariant": "v"
                }
            }
        });
        Arc::new(FlagSet::from_json(document.to_string()).unwrap())
    };

    let mut current = load(false);
    let previous = Arc::clone(&current);
    let reader = std::thread::spawn(move || {
        assert_eq!(
            previous
                .resolve_as::<bool>("sample", &Context::new())
                .unwrap()
                .value(),
            Some(false)
        );
    });
    current = load(true);
    assert_eq!(
        current
            .resolve_as::<bool>("sample", &Context::new())
            .unwrap()
            .value(),
        Some(true)
    );
    reader.join().unwrap();
}

#[test]
fn explicit_time_and_terminal_details_work_without_mutating_context() {
    let snapshot = FlagSet::from_json(r#"{
        "metadata": { "flagSetId": "markets", "currency": "GBP" },
        "flags": {
            "opening": {
                "state": "ENABLED",
                "variants": { "live": "Welcome", "closed": "Closed" },
                "defaultVariant": "closed",
                "metadata": { "country": "GB" },
                "targeting": { "if": [
                    { ">=": [{ "var": "$flagd.timestamp" }, 100] },
                    { "resolve": ["live", "MARKET_OPEN", [["currency", "EUR"], ["flagSetId", "spoof"]]] },
                    null
                ] }
            }
        }
    }"#).unwrap();
    let context = json!({ "$flagd": { "timestamp": 999 } });
    let context = context.as_object().unwrap();
    let closed = snapshot.resolve_at("opening", context, 99).unwrap();
    assert_eq!(closed.value().unwrap(), "Closed");
    assert_eq!(closed.reason, Reason::Default);
    let opened = snapshot.resolve_at("opening", context, 100).unwrap();
    assert_eq!(opened.value().unwrap(), "Welcome");
    assert_eq!(opened.variant.unwrap().name, "live");
    assert_eq!(opened.reason.as_str(), "MARKET_OPEN");
    assert_eq!(opened.metadata["currency"], "EUR");
    assert_eq!(opened.metadata["country"], "GB");
    assert_eq!(opened.metadata["flagSetId"], "markets");
    assert_eq!(context["$flagd"], json!({ "timestamp": 999 }));
}

#[test]
fn a_bad_default_rejects_snapshot_but_a_bad_rule_affects_only_its_flag() {
    assert!(matches!(
        FlagSet::from_json(
            r#"{"flags":{"a":{"state":"ENABLED","variants":{},"defaultVariant":"absent"}}}"#
        ),
        Err(LoadError::InvalidDefault { .. })
    ));
    let snapshot = FlagSet::from_json(
        r#"{
        "$evaluators": { "recursive": { "$ref": "recursive" } },
        "flags": {
            "a": { "state": "ENABLED", "variants": { "v": true }, "defaultVariant": "v" },
            "b": { "state": "ENABLED", "variants": {}, "targeting": { "$ref": "recursive" } }
        }
    }"#,
    )
    .unwrap();
    assert_eq!(
        snapshot.resolve("a", &Context::new()).unwrap().value(),
        Some(&Value::Bool(true))
    );
    assert!(matches!(
        snapshot.resolve("b", &Context::new()),
        Err(EvaluationError::Targeting { .. })
    ));
}

#[test]
fn targeting_string_selects_its_exact_variant_name() {
    for name in ["R&D", r#"say "yes""#, r"a\b", "null"] {
        let document = json!({
            "flags": {
                "plain": {
                    "state": "ENABLED",
                    "variants": {(name): true},
                    "targeting": {"if": [true, name, null]}
                },
                "terminal": {
                    "state": "ENABLED",
                    "variants": {(name): true},
                    "targeting": {"resolve": [name]}
                }
            }
        });
        let flags = FlagSet::from_json(document.to_string()).unwrap();
        let context = Context::new();
        let plain = flags.resolve_as::<bool>("plain", &context).unwrap();
        let terminal = flags.resolve_as::<bool>("terminal", &context).unwrap();
        assert_eq!(plain, terminal, "{name}");
        assert_eq!(plain.reason, Reason::TargetingMatch);
        let variant = plain.variant.unwrap();
        assert_eq!(variant.name, name);
        assert!(variant.value);
    }
}

#[test]
fn shared_evaluators_must_be_self_contained() {
    let flags = FlagSet::from_json(
        r#"{
        "$evaluators": {
            "leaf": {"if": [true, "on", null]},
            "chain": {"if": [{"var": "reachNested"}, {"$ref": "leaf"}, "on"]}
        },
        "flags": {
            "direct": {"state": "ENABLED", "variants": {"on": true}, "targeting": {"$ref": "leaf"}},
            "nested": {"state": "ENABLED", "variants": {"on": true}, "targeting": {"$ref": "chain"}}
        }
    }"#,
    )
    .unwrap();
    let mut context = Context::new();
    for key in ["direct", "nested"] {
        assert_eq!(
            flags.resolve_as::<bool>(key, &context).unwrap().value(),
            Some(true)
        );
    }
    context.insert("reachNested".into(), true.into());
    assert!(matches!(
        flags.resolve("nested", &context),
        Err(EvaluationError::Targeting { .. })
    ));
}

#[test]
fn array_documents_keep_keys_in_separate_flag_sets() {
    let flags = FlagSet::from_json(r#"{
        "metadata": { "flagSetId": "default" },
        "flags": [
            { "key": "checkout", "state": "ENABLED", "defaultVariant": "on", "variants": { "on": true } },
            { "key": "checkout", "state": "ENABLED", "defaultVariant": "off", "variants": { "off": false },
              "metadata": { "flagSetId": "pilot" } }
        ]
    }"#).unwrap();
    let unscoped = flags.resolve("checkout", &Context::new()).unwrap();
    assert_eq!(unscoped.value().unwrap(), &false);
    assert_eq!(unscoped.metadata["flagSetId"], "pilot");
    assert_eq!(
        flags
            .resolve_in("default", "checkout", &Context::new())
            .unwrap()
            .value()
            .unwrap(),
        &true
    );
    assert_eq!(
        flags
            .resolve_in("pilot", "checkout", &Context::new())
            .unwrap()
            .value()
            .unwrap(),
        &false
    );
}

#[test]
fn native_types_and_caller_fallback_keep_resolution_details() {
    let flags = FlagSet::from_json(r#"{
        "metadata": { "owner": "billing" },
        "flags": {
            "none": { "state": "ENABLED", "variants": { "on": true } },
            "disabled": { "state": "DISABLED", "variants": { "on": true }, "defaultVariant": "on" },
            "num": { "state": "ENABLED", "variants": { "n": 10.0 }, "defaultVariant": "n" },
            "unsafe-int": { "state": "ENABLED", "variants": { "n": 9007199254740993 }, "defaultVariant": "n" }
        }
    }"#).unwrap();
    let ctx = Context::new();
    assert!(flags.resolve_or("none", &ctx, true).unwrap());
    assert_eq!(
        flags.resolve("disabled", &ctx).unwrap().reason,
        Reason::Disabled
    );
    assert_eq!(
        flags.resolve_as::<i64>("num", &ctx).unwrap().value(),
        Some(10)
    );
    assert_eq!(
        flags.resolve_as::<f64>("num", &ctx).unwrap().value(),
        Some(10.0)
    );
    for key in ["num", "unsafe-int"] {
        let error = if key == "num" {
            flags.resolve_as::<bool>(key, &ctx).unwrap_err()
        } else {
            flags.resolve_as::<i64>(key, &ctx).unwrap_err()
        };
        assert!(
            matches!(error, EvaluationError::TypeMismatch { variant, metadata, .. }
            if variant == "n" && metadata["owner"] == "billing")
        );
    }
    assert_eq!(
        flags
            .resolve("unsafe-int", &ctx)
            .unwrap()
            .value()
            .unwrap()
            .as_u64(),
        Some(9007199254740992)
    );
}

#[test]
fn go_targeting_dialect_edge_cases() {
    let fixtures = [
        (
            json!({"if": [{"in": [5, [[1, 10]]]}, "on", "off"]}),
            json!({}),
            "on",
        ),
        (json!({"var": ["tier", "on"]}), json!({"tier": null}), "on"),
        (
            json!({"if": [{"some": [{"var": "items"}, {"==": [{"var": "role"}, "admin"]}]}, "on", "off"]}),
            json!({"role": "admin", "items": [{"role": "user"}]}),
            "on",
        ),
        (
            json!({"if": [{"some": [{"var": "items"}, {"==": [{"var": ".role"}, "admin"]}]}, "on", "off"]}),
            json!({"role": "admin", "items": [{"role": "user"}]}),
            "off",
        ),
        (
            json!({"fractional": [{"a": 1, "b": 2}, ["on"]]}),
            json!({}),
            "on",
        ),
        (json!({"resolve": "on"}), json!({}), "off"),
        (
            json!({"if": [{"resolve": ["on"]}, "on", "off"]}),
            json!({}),
            "off",
        ),
        (json!({"resolve": [1e-7]}), json!({}), "1e-7"),
        (
            json!({"if": [{"contains_all": [["a", "b"], ["b"]]}, "on", "off"]}),
            json!({}),
            "on",
        ),
        (
            json!({"if": [{"===": [{"abs": -1}, 1]}, "on", "off"]}),
            json!({}),
            "on",
        ),
        (
            json!({"if": [{"set": [{}, "region", "eu"]}, "on", "off"]}),
            json!({}),
            "on",
        ),
    ];
    for (targeting, context, expected) in fixtures {
        let rules = json!({
            "flags": { "rule": {
                "state": "ENABLED",
                "defaultVariant": "off",
                "variants": { "on": "on", "off": "off", "1e-7": "small" },
                "targeting": targeting
            } }
        });
        let flags = FlagSet::from_json(rules.to_string()).unwrap();
        let result = flags.resolve("rule", context.as_object().unwrap()).unwrap();
        assert_eq!(
            result.variant.unwrap().name,
            expected,
            "{targeting} with {context}"
        );
    }
}
