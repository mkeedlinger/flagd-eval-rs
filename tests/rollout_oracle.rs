use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use flagd_eval::FlagSet;
use serde_json::{Value, json};

#[test]
#[ignore = "requires the pinned Go oracle; see README.md"]
fn matches_go_rollout_buckets() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/oracle/rollout.json");
    let flags = FlagSet::from_json(std::fs::read(&fixture).unwrap()).unwrap();
    let mut go = Command::new(std::env::var_os("FLAGD_GO_ORACLE").expect("set FLAGD_GO_ORACLE"))
        .arg(&fixture)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut requests = go.stdin.take().unwrap();
    let mut results = BufReader::new(go.stdout.take().unwrap()).lines();
    let mut selected = BTreeSet::new();
    let mut count = 0;
    for index in 0..512 {
        let targeting_key = format!("customer-日本語-{index}");
        let contexts = [
            ("implicit", json!({ "targetingKey": targeting_key })),
            ("explicit", json!({ "seed": targeting_key })),
            ("explicit", json!({ "seed": index })),
            (
                "explicit",
                json!({ "seed": { "z": [targeting_key, -index, null], "aa": index as f64 / 8.0 } }),
            ),
        ];
        for (key, context) in contexts {
            writeln!(
                requests,
                "{}",
                json!({"key": key, "kind": "Boolean", "context": context})
            )
            .unwrap();
            let upstream: Value = serde_json::from_str(&results.next().unwrap().unwrap()).unwrap();
            let local = flags.resolve(key, context.as_object().unwrap()).unwrap();
            let variant = local.variant.unwrap();
            let actual = json!({
                "value": variant.value,
                "variant": variant.name,
                "reason": local.reason.as_str(),
                "metadata": local.metadata,
            });
            assert_eq!(actual, upstream, "{key}: {context}");
            selected.insert((key, variant.name));
            count += 1;
        }
    }
    drop(requests);
    assert!(go.wait().unwrap().success());
    assert_eq!(
        selected.len(),
        4,
        "both variants should be seen for both flags"
    );
    eprintln!("{count} exact rollout matches against pinned Go flagd");
}
