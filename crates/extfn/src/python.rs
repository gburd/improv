//! Python subprocess runner.
//!
//! Invokes `python3 -I -S -` (isolated, no site, program on stdin). Because
//! `python3 -` consumes stdin as the *program*, the user body and the JSON
//! args payload travel inside one JSON document embedded as a Python string
//! literal (still via stdin, never interpolated into a shell command line; no
//! shell is spawned). JSON escaping is exact, so the body reaches `exec`
//! byte for byte, backslashes and `"""` included. The driver
//! binds `args` (a list), `exec`s the user body as a module of its own (so a
//! function in it sees its imports, `args` and itself), which must assign
//! `result`, and prints one JSON envelope to stdout: `{"ok": <value>}` or
//! `{"error": "<msg>"}`. The shared [`crate::runner`] enforces the wall-clock
//! timeout with a hard kill.

use crate::marshal::value_to_json;
use crate::runner;
use crate::sandbox;
use crate::{ExtFnError, ExternalFn};
use improv_core_model::Value;
use serde_json::json;
use std::time::Duration;

/// Build the full program: a fixed driver plus one JSON literal carrying the
/// body and the args.
fn program(body: &str, args_json: serde_json::Value) -> String {
    let payload_lit = py_str_literal(&json!({ "body": body, "args": args_json }).to_string());
    format!(
        r#"import sys, json
_payload = json.loads({payload_lit})
_ns = {{"__builtins__": __builtins__, "args": _payload["args"]}}
try:
    exec(_payload["body"], _ns)
    if "result" not in _ns:
        print(json.dumps({{"error": "function body did not set `result`"}}))
    else:
        print(json.dumps({{"ok": _ns["result"]}}))
except Exception as e:
    print(json.dumps({{"error": "{{}}: {{}}".format(type(e).__name__, e)}}))
"#
    )
}

/// Run the function. Assumes arity/type checks already passed.
pub fn eval(f: &ExternalFn, args: &[Value], timeout: Duration) -> Result<Value, ExtFnError> {
    eval_with(f, args, timeout, sandbox::policy_for())
}

/// [`eval`] under an explicit sandbox policy (tests compare policies).
pub(crate) fn eval_with(
    f: &ExternalFn,
    args: &[Value],
    timeout: Duration,
    policy: sandbox::SandboxPolicy,
) -> Result<Value, ExtFnError> {
    let args_json = args.iter().map(value_to_json).collect();
    let prog = program(&f.body, args_json);

    let out = runner::run_interpreter(
        "python3",
        &["-I", "-S", "-"],
        &prog,
        timeout,
        "python",
        policy,
    )?;
    runner::parse_envelope(&out.stdout, &out.stderr, f.return_type, "python")
}

/// Encode a Rust string as a Python string literal. serde_json emits a valid
/// double-quoted string whose escapes Python accepts for these characters.
fn py_str_literal(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}
