# flagd-eval

Resolve flagd rules locally in Rust. Compile a JSON flag set once, then use the
same immutable snapshot for any number of synchronous lookups. The application
provides the JSON bytes and decides when to replace the snapshot.

> **Disclaimer:** This project is almost entirely vibe-coded (AI-generated). It
> aims to be a more idiomatic, "Rusty" alternative to the local evaluation engine
> in OpenFeature's [`open-feature-flagd`](https://github.com/open-feature/rust-sdk-contrib/tree/main/crates/flagd)
> provider—not a drop-in replacement for the full provider. Treat "better" as the
> goal, not a guarantee; review and validate it for your use case.

## Quick start

Add the crate as a path dependency with Rust 1.98 or newer:

```sh
cargo add flagd-eval --path /path/to/flagd/evaluator
```

```rust
use flagd_eval::{Context, FlagSet};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let flags = FlagSet::from_json(r#"{
      "flags": {
        "new-checkout": {
          "state": "ENABLED",
          "variants": { "on": true, "off": false },
          "defaultVariant": "off",
          "targeting": { "fractional": [["on", 10], ["off", 90]] }
        }
      }
    }"#)?;

    let mut context = Context::new();
    context.insert("targetingKey".into(), "customer-42".into());
    let checkout_enabled = flags.resolve_or("new-checkout", &context, false)?;
    println!("New checkout enabled: {checkout_enabled}");
    Ok(())
}
```

`resolve` returns the variant, reason, and merged metadata. Selected JSON
values are borrowed from the snapshot. Disabled flags and flags with no
matching or default variant return a reason and no variant; `resolve_or` uses
the fallback in those cases. Errors such as a missing key or invalid targeting
are returned separately. `resolve_as` provides the same details with a native
Rust value and uses flagd's strict numeric range. Raw values and metadata
follow Go flagd's float64 rounding above the safe integer range.

## Advanced lookups

Typed lookups follow the [accepted numeric coercion contract](https://github.com/open-feature/flagd/blob/1581ce82cf3dcfc854812b19a5adaa19c3710499/docs/architecture-decisions/numeric-coercion.md).
The pinned Go daemon still defaults to a transitional mode that accepts some
values outside this range and can round them silently. The Rust typed API
enforces the accepted contract in all lookups.

For replay or time-based targeting, use `resolve_at` and supply Unix seconds:

```rust
use flagd_eval::{Context, FlagSet, Reason};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let flags = FlagSet::from_json(r#"{
      "flags": {
        "launch": {
          "state": "ENABLED",
          "variants": { "open": true, "closed": false },
          "defaultVariant": "closed",
          "targeting": { "if": [
            { ">=": [{ "var": "$flagd.timestamp" }, 1800000000] },
            { "resolve": ["open", "LAUNCHED", [["wave", "spring"]]] },
            null
          ] }
        }
      }
    }"#)?;

    let result = flags.resolve_at("launch", &Context::new(), 1_800_000_000)?;
    assert_eq!(result.variant.unwrap().name, "open");
    assert_eq!(result.reason, Reason::Custom("LAUNCHED".into()));
    assert_eq!(result.metadata["wave"], "spring");
    Ok(())
}
```

Both flagd JSON shapes are supported: a map of named flags or an array of flags
with explicit keys. For duplicate keys in one snapshot, unscoped lookup follows
flagd and selects the highest `flagSetId` in byte order. An unnamed set sorts
by a process-local UUID, as in flagd. The winner is stable within a process
for a given snapshot, but may differ across processes if the named ID sorts
within the UUID range. Use `resolve_in` to select a specific
scope regardless of that ordering, or pass an empty ID for the unnamed set.
`resolve_in` and `resolve_at` return raw JSON values.

## Loading and replacing snapshots

Use `Arc<FlagSet>` when multiple threads need the same snapshot. Compile the
next snapshot with `from_json` before swapping it in. If loading fails, keep
the previous snapshot. Readers holding it can finish after a successful swap.

Each indexed flag needs an explicit `state` of `"ENABLED"` or `"DISABLED"`.
Flag-set and flag metadata values must be strings, numbers, or booleans.
`null` is accepted for compatibility: a flag's `null` removes an inherited
metadata value from the resolution. Arrays and objects in metadata cause
`LoadError::InvalidMetadata`; object variants are supported.

When targeting runs, each context attribute can contain up to 128 nested
arrays or objects. An attribute over that limit returns
`EvaluationError::Targeting`. Caller-supplied `$flagd` is ignored and
replaced with the evaluator's own values. Targeting evaluation has no
operation-count budget.

Known `$ref` entries expand across the document. The pinned Go evaluator
processes each reference name once in unspecified map order, so even a
compact reference chain can resolve or fail depending on the process. Its
text replacement can also miss references introduced with whitespace. The
[pinned provider specification](https://github.com/open-feature/flagd/blob/1581ce82cf3dcfc854812b19a5adaa19c3710499/docs/reference/specifications/providers.md#shared-evaluator-resolution)
requires shared evaluators to be self-contained. This library substitutes each
reference once. A nested or unresolved reference in a targeting expression
fails only if evaluation reaches it.

## Conformance

### Coverage and compatibility boundaries

Specification paths below refer to flagd commit
`1581ce82cf3dcfc854812b19a5adaa19c3710499`; fixture paths refer to the
testbed revision pinned below.

| Behavior | Pinned contract | Verification |
| --- | --- | --- |
| Local targeting, variant lookup, defaults, disabled flags, and errors | `docs/reference/specifications/providers.md` (In-Process Resolver) and `docs/reference/flag-definitions.md` | `evaluator/gherkin/` and provider `gherkin/targeting.feature`, `evaluation.feature`, and `disabled.feature`; differential tests for operator edge cases |
| `targetingKey`, `$flagd.flagKey`, and Unix-seconds timestamp | Provider specification (Targeting Key and `$flagd` Properties); generated `$flagd` takes precedence | Targeting fixtures, the reserved-context Go probe, and the deterministic `resolve_at` snapshot test |
| Sticky fractional rollout and semantic-version and string comparisons | `docs/reference/specifications/custom-operations/` | Targeting fixtures and 2,048 exact CBOR rollout assignments; pre-CBOR vectors are historical |
| Single-level shared evaluator substitution | Provider specification (Shared Evaluator Resolution) | Evaluator-reference fixtures and an independent self-contained-evaluator test; Go's order-dependent expansion of unsupported chains is an implementation quirk |
| Typed numeric conversion and safe range | Accepted `docs/architecture-decisions/numeric-coercion.md` | Precision fixtures and strict Go boundary tests; transitional Go rounding outside that range is observed separately |
| Flag metadata precedence and rule details | Provider specification (Flag Metadata), flag definitions, and targeting fixtures for `resolve` | Metadata, selector-fixture, and targeting tests; exact comparisons for null overrides |
| Raw input depth | The specification sets no threshold; the pinned Go JSON parser accepts up to 10,000 nested containers | Full selected values match through depth 10,000; both loaders reject 10,001. Rust uses a separate stack segment to load and drop deep snapshots. Targeting expressions have a separate compiler depth limit. |

Rust rejects indexed flags with missing, null, or invalid states rather than
treating them as enabled as pinned Go does. The pinned flag schema requires
both a valid state and scalar metadata; Go's loader also accepts object
metadata, which Rust rejects.

The pinned `sem_ver` specification requires semantic version strings. Rust
uses the SemVer 2.0.0 grammar (`major.minor.patch`, with optional prerelease
and build suffixes). Numeric operands, partial strings, and `v`/`V` prefixes
return null. Testbed rows expecting Go's extensions are excluded from the
spec suite and checked separately against Go.

The fractional spec clamps negative integer weights to zero. Rust also
clamps weights below `i64::MIN`; the pinned Go implementation falls back
for those weights because it converts to `int64` before clamping.

Plain string results and `resolve` use the same decoded variant keys. In
pinned Go, plain string results go through JSON escaping before lookup,
which can change keys such as `R&D` or keys containing quotes or backslashes.

Transport, sync metadata retrieval, watch events, and refresh are provider
concerns. Callers can supply enriched context directly to the evaluator.
The matrix identifies the tested contract; it does not prove equivalence for
every possible JSON Logic expression.

### JSON Logic operator inventory

The pinned Go evaluator uses `github.com/diegoholiveira/jsonlogic/v3` v3.10.2.
Its `operation.go` registers 39 operators, excluding flagd's own operators.
The pinned testbed targeting definitions reference 22 of those 39. The
remaining operators are exercised by the Rust snapshot or Go-oracle tests
listed here; this is operator coverage, not exhaustive input coverage.

| Family | Operators | Coverage |
| --- | --- | --- |
| Variables and missing fields | `var`, `missing`, `missing_some` | Testbed fixtures; oracle cases for null paths, defaults, falsy values, and minimum counts; scoped reads in iterator and reducer probes |
| Equality and ordering | `==`, `!=`, `===`, `!==`, `<`, `<=`, `>`, `>=` | Testbed operator fixtures and mixed-type comparison matrix |
| Logic and branches | `!`, `!!`, `and`, `or`, `if`, `?:` | Testbed operator fixtures; truth arguments, alias, and branch laziness probes |
| Arithmetic and extrema | `+`, `-`, `*`, `/`, `%`, `abs`, `max`, `min` | Testbed operator fixtures, conditional alias and extrema probe, computed rollout and metadata tests |
| Strings and membership | `cat`, `substr`, `in` | Testbed fixtures and differential cases for Unicode, negative offsets and lengths, concatenation, inclusive ranges, and invalid operands |
| Array operations | `map`, `filter`, `reduce`, `all`, `some`, `none`, `merge` | Differential cases for literal data, arity, source and predicate types, reducer scope and coercion, and flattening |
| Go JSON Logic extensions | `set`, `contains_all`, `contains_any`, `contains_none` | Differential cases for copy semantics, literal keys, and membership boundaries |

The pinned `flagd-schemas` v0.2.15 `json/targeting.json` describes lookup
defaults and missing-key reporting, but does not specify whether a null
value counts as missing. The evaluator follows pinned Go: absent and null
paths count as missing, while `false`, `0`, and `""` count as present.

### Reproduce the verification

Run from the crate directory with Rust 1.98 or newer. The local tests and
both examples in this README run with:

```sh
cargo test --locked
```

The conformance tests pin OpenFeature's flagd-testbed v3.12.0
(`17a38e210709d2920bca3c35017bca105d3b1b48`). Its evaluator fixtures and
evaluation-specific provider cases are read from that Git revision. To run
the shared fixtures without Go:

```sh
verification_dir=$(mktemp -d)
git clone --depth 1 --branch v3.12.0 https://github.com/open-feature/flagd-testbed.git \
  "$verification_dir/testbed"
FLAGD_TESTBED="$verification_dir/testbed" \
  cargo test --locked --test conformance conformance -- --ignored --nocapture
```

For the full suite, build the pinned Go evaluator and its test adapter in the
same scratch directory. Use Go 1.27 to reproduce the pinned oracle:

```sh
git init -q "$verification_dir/flagd"
git -C "$verification_dir/flagd" fetch --depth 1 https://github.com/open-feature/flagd.git \
  1581ce82cf3dcfc854812b19a5adaa19c3710499
git -C "$verification_dir/flagd" checkout --detach FETCH_HEAD
go -C "$verification_dir/flagd/core" build \
  -o "$verification_dir/flagd-go-oracle" "$PWD/tests/oracle/main.go"
FLAGD_TESTBED="$verification_dir/testbed" FLAGD_GO_ORACLE="$verification_dir/flagd-go-oracle" \
  cargo test --locked -- --include-ignored --nocapture
```

The full run checks 449 shared fixture cases and 34 `sem_ver` fixture cases
with separate Rust and Go expectations. It also compares resolution details in
differential tests, including 2,048 exact CBOR rollout assignments. Legacy
pre-CBOR vectors and provider-specific behavior such as transport and change
notifications are outside this evaluator's scope.
