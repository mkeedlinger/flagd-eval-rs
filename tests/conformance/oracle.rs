use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tempfile::NamedTempFile;

use super::{Details, ErrorCode, Request, ValueType};
use flagd_eval::Resolution;

pub(super) struct Oracle {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    _rules: NamedTempFile,
}

#[derive(Debug, Deserialize)]
pub(super) struct Reply {
    pub(super) value: Value,
    pub(super) variant: String,
    pub(super) reason: String,
    metadata: Map<String, Value>,
    #[serde(default)]
    pub(super) error: String,
}

impl Oracle {
    pub(super) fn spawn(executable: &Path, bytes: &[u8]) -> Result<Self, String> {
        Self::spawn_with_numeric_mode(executable, bytes, false)
    }

    pub(super) fn spawn_with_numeric_mode(
        executable: &Path,
        bytes: &[u8],
        legacy: bool,
    ) -> Result<Self, String> {
        let mut rules = NamedTempFile::new().map_err(|error| error.to_string())?;
        rules.write_all(bytes).map_err(|error| error.to_string())?;
        let mut child = Command::new(executable)
            .arg(rules.path())
            .env(
                "FLAGD_ORACLE_LEGACY_NUMERIC",
                if legacy { "1" } else { "0" },
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| format!("start Go oracle {}: {error}", executable.display()))?;
        let input = child.stdin.take().expect("oracle stdin is piped");
        let output = BufReader::new(child.stdout.take().expect("oracle stdout is piped"));
        Ok(Self {
            child,
            input,
            output,
            _rules: rules,
        })
    }

    pub(super) fn compare(
        &mut self,
        request: &Request,
        context: &Map<String, Value>,
        actual: &Details,
    ) -> Result<(), String> {
        let kind = match request.kind {
            ValueType::Boolean => "Boolean",
            ValueType::String => "String",
            ValueType::Integer => "Integer",
            ValueType::Float => "Float",
            ValueType::Object => "Object",
        };
        let reply = self.evaluate(&request.key, kind, context)?;
        let error = ErrorCode::parse(&reply.error)?;
        let variant = (!reply.variant.is_empty()).then_some(reply.variant.as_str());
        let value = if error.is_none() && variant.is_some() {
            &reply.value
        } else {
            &request.fallback
        };
        if actual.error != error
            || actual.variant.as_deref() != variant
            || actual.reason != reply.reason
            || !same_json(&actual.value, value)
            || !same_object(&actual.metadata, &reply.metadata)
        {
            return Err(format!(
                "Go oracle mismatch for {:?} ({kind}) with {context:?}: Rust {actual:?}; Go {reply:?}",
                request.key,
            ));
        }
        Ok(())
    }

    pub(super) fn compare_raw(&mut self, key: &str, actual: Resolution<'_>) -> Result<(), String> {
        let reply = self.evaluate(key, "Raw", &Map::new())?;
        let variant = actual
            .variant
            .ok_or_else(|| format!("no Rust variant for {key}"))?;
        // Do not compare via as_f64: that would hide the exact integer
        // differences this check is intended to catch.
        if !reply.error.is_empty()
            || variant.name != reply.variant
            || *variant.value != reply.value
            || actual.reason.as_str() != reply.reason
            || actual.metadata != reply.metadata
        {
            return Err(format!(
                "raw Go oracle mismatch for {key}: Rust {variant:?}, {:?}; Go {reply:?}",
                actual.metadata
            ));
        }
        Ok(())
    }

    pub(super) fn evaluate(
        &mut self,
        key: &str,
        kind: &str,
        context: &Map<String, Value>,
    ) -> Result<Reply, String> {
        let query = json!({"key": key, "kind": kind, "context": context});
        writeln!(self.input, "{query}").map_err(|error| format!("write Go oracle: {error}"))?;
        let mut line = String::new();
        self.output
            .read_line(&mut line)
            .map_err(|error| format!("read Go oracle: {error}"))?;
        // Responses come from the pinned child process using bounded test
        // fixtures, some of which deliberately exceed serde_json's default.
        let mut parser = serde_json::Deserializer::from_str(&line);
        parser.disable_recursion_limit();
        let decode_error =
            |error| format!("invalid Go oracle reply for {query}: {error}: {line:?}");
        let reply = Reply::deserialize(&mut parser).map_err(decode_error)?;
        parser.end().map_err(decode_error)?;
        Ok(reply)
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        // The oracle reads until EOF. Terminate and reap it before removing the rules file.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn same_object(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(key, value)| b.get(key).is_some_and(|other| same_json(value, other)))
}

fn same_json(a: &Value, b: &Value) -> bool {
    match (a, b) {
        // Go's JSON encoder serializes integral floats as integers. The
        // independent Gherkin assertions check the native Rust number types.
        (Value::Number(a), Value::Number(b)) if a.is_f64() || b.is_f64() => {
            a.as_f64() == b.as_f64()
        }
        (Value::Object(a), Value::Object(b)) => same_object(a, b),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_json(a, b))
        }
        _ => a == b,
    }
}
