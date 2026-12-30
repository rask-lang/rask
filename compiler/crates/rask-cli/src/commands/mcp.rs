// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask mcp`: the compiler's existing commands, served to an agent harness
//! over the Model Context Protocol (JSON-RPC, one message per line on stdin
//! and stdout).
//!
//! Opt-in: it does nothing until a harness is configured to start it. Each
//! tool runs one `rask` command in a fresh process and answers with what
//! that command printed, so the server can't drift from the CLI and keeps no
//! state between calls. It writes no files of its own: applying a suggested
//! fix is the harness's job, where the user approves edits.

use std::io::{BufRead, Write};
use std::process::Command;

use serde_json::{json, Value};

/// The protocol version answered when the client asks for one this server
/// doesn't know.
const PROTOCOL_VERSION: &str = "2025-06-18";
const KNOWN_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

struct Tool {
    name: &'static str,
    description: &'static str,
    /// The arguments it takes, in the order they go on the command line.
    args: &'static [Arg],
    /// The `rask` command line, the arguments appended.
    command: &'static [&'static str],
}

struct Arg {
    name: &'static str,
    about: &'static str,
    pass: Pass,
}

/// How an argument reaches the command line.
enum Pass {
    /// A required string, appended as it is.
    Positional,
    /// An optional string, appended after this flag.
    Flag(&'static str),
    /// An optional boolean; true appends this flag.
    Switch(&'static str),
}

const fn positional(name: &'static str, about: &'static str) -> Arg {
    Arg { name, about, pass: Pass::Positional }
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "check",
        description: "Type-check a Rask file or package without building it. Returns the compiler's \
                      diagnostics as JSON: error code, location, message, and a suggested \
                      replacement when the fix is mechanical.",
        args: &[positional("path", "A .rk file or a package directory")],
        command: &["check", "--json"],
    },
    Tool {
        name: "build_claims",
        description: "Build a package's claims and run them, as `rask build` does. Returns each \
                      claim's verdict as JSON; a false claim comes with the smallest \
                      counterexample found and the assertion that failed. Claims files \
                      (claims.rk and the sources under [claims] in rask.toml) are written by \
                      people: a false claim means the code is wrong, so fix the code, never \
                      the claim.",
        args: &[positional("path", "A package directory")],
        command: &["claims", "--json"],
    },
    Tool {
        name: "explain",
        description: "Explain a Rask error code (`E0308`, `E0950`, ...): what it means, why the \
                      rule exists, and an example with its fix.",
        args: &[positional("code", "An error code, like E0308")],
        command: &["explain"],
    },
    Tool {
        name: "api",
        description: "List the public API of a Rask module or package as JSON: its functions, \
                      structs, enums and their signatures.",
        args: &[positional("path", "A .rk file or a directory")],
        command: &["api", "--json"],
    },
    Tool {
        name: "def",
        description: "Where a Rask symbol is declared: file:line:col, its doc comment and its \
                      declaration, as JSON. Name it as `api` prints it (`Parser.next`, \
                      `Token.Plus`) or by a file:line:col where it is written.",
        args: &[SYMBOL, PROJECT],
        command: &["def", "--json"],
    },
    Tool {
        name: "refs",
        description: "Every use of a Rask symbol, the declaration first, as JSON. Unlike grep it \
                      tells a method from a field or a local of the same name.",
        args: &[SYMBOL, PROJECT],
        command: &["refs", "--json"],
    },
    Tool {
        name: "outline",
        description: "A Rask file's top-level items and methods with line numbers, as JSON.",
        args: &[positional("file", "A .rk file")],
        command: &["outline", "--json"],
    },
    Tool {
        name: "rename",
        description: "Rename a Rask symbol everywhere it is used. Returns a unified diff and \
                      writes nothing: apply it with your own file tools. Refuses, saying why, \
                      when the result wouldn't compile or would change meaning.",
        args: &[
            SYMBOL,
            positional("new_name", "The new name"),
            PROJECT,
            Arg {
                name: "keep_wire",
                about: "For a field encoded by name: keep the old key in the encoded form",
                pass: Pass::Switch("--keep-wire"),
            },
        ],
        command: &["rename"],
    },
    Tool {
        name: "briefing",
        description: "The Rask language card and how to work in a Rask project: building, \
                      testing, reading diagnostics, and what claims are. Read it before writing \
                      Rask.",
        args: &[],
        command: &["help", "agents"],
    },
];

const SYMBOL: Arg = positional("symbol", "A name as `api` prints it (`Parser.next`), or file:line:col");
const PROJECT: Arg = Arg {
    name: "path",
    about: "A file or directory in the project to search (default: the current directory)",
    pass: Pass::Flag("--path"),
};

pub fn cmd_mcp() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = handle(&line) {
            if writeln!(stdout, "{reply}").and_then(|_| stdout.flush()).is_err() {
                break;
            }
        }
    }
}

/// The reply to one message, or `None` for a notification.
pub fn handle(line: &str) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(error(Value::Null, -32700, &format!("not JSON: {e}"))),
    };
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or_default();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    // A notification has no id and gets no reply.
    let id = id?;
    let result = match method {
        "initialize" => initialize(&params),
        "ping" => json!({}),
        "tools/list" => tools_list(),
        "tools/call" => match tools_call(&params) {
            Ok(r) => r,
            Err(msg) => return Some(error(id, -32602, &msg)),
        },
        other => return Some(error(id, -32601, &format!("no method `{other}`"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialize(params: &Value) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = asked.filter(|v| KNOWN_VERSIONS.contains(v)).unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "rask", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "Rask's compiler. Call `briefing` before writing Rask; `check` after \
                         editing; `build_claims` before calling a change done.",
    })
}

fn tools_list() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|t| {
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for a in t.args {
                let ty = if matches!(a.pass, Pass::Switch(_)) { "boolean" } else { "string" };
                properties.insert(a.name.into(), json!({ "type": ty, "description": a.about }));
                if matches!(a.pass, Pass::Positional) {
                    required.push(a.name);
                }
            }
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": { "type": "object", "properties": properties, "required": required },
            })
        })
        .collect();
    json!({ "tools": tools })
}

fn tools_call(params: &Value) -> Result<Value, String> {
    let name = params.get("name").and_then(Value::as_str).ok_or("tools/call needs a `name`")?;
    let tool = TOOLS.iter().find(|t| t.name == name).ok_or_else(|| format!("no tool `{name}`"))?;
    let mut args: Vec<String> = tool.command.iter().map(|s| s.to_string()).collect();
    let given = params.get("arguments");
    for a in tool.args {
        let value = given.and_then(|g| g.get(a.name)).filter(|v| !v.is_null());
        match a.pass {
            Pass::Switch(flag) => match value {
                None => {}
                Some(Value::Bool(on)) => {
                    if *on {
                        args.push(flag.to_string());
                    }
                }
                Some(_) => return Err(format!("`{}` must be a boolean", a.name)),
            },
            Pass::Positional | Pass::Flag(_) => {
                let Some(value) = value else {
                    if matches!(a.pass, Pass::Positional) {
                        return Err(format!("`{name}` needs a string `{}`", a.name));
                    }
                    continue;
                };
                let value = value.as_str().ok_or_else(|| format!("`{}` must be a string", a.name))?;
                // An argument is a value, never a flag for the command.
                if value.starts_with('-') {
                    return Err(format!("`{}` can't start with `-`", a.name));
                }
                if let Pass::Flag(flag) = a.pass {
                    args.push(flag.to_string());
                }
                args.push(value.to_string());
            }
        }
    }
    Ok(run(&args))
}

/// Run `rask <args>` and answer with what it printed. A command that ran and
/// reported errors is a result, not a failed call; only a command that
/// couldn't run at all is an error.
fn run(args: &[String]) -> Value {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return tool_error(&format!("can't find the rask binary: {e}")),
    };
    let out = match Command::new(exe).args(args).env("NO_COLOR", "1").output() {
        Ok(out) => out,
        Err(e) => return tool_error(&format!("running rask: {e}")),
    };
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    let code = out.status.code().unwrap_or(-1);
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": { "exit_code": code },
        "isError": false,
    })
}

fn tool_error(message: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notification_gets_no_reply() {
        assert!(handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    }

    #[test]
    fn initialize_answers_a_version_it_knows() {
        let r = handle(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#).unwrap();
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSION);
        let r = handle(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
    }

    #[test]
    fn every_tool_is_listed_with_its_argument() {
        let r = handle(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        let check = tools.iter().find(|t| t["name"] == "check").unwrap();
        assert_eq!(check["inputSchema"]["required"][0], "path");
    }

    #[test]
    fn a_flag_where_a_path_belongs_is_refused() {
        let r = handle(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"check","arguments":{"path":"--release"}}}"#).unwrap();
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn rename_takes_its_arguments_in_order_and_flags_by_name() {
        let r = handle(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        let rename = r["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "rename").unwrap().clone();
        assert_eq!(rename["inputSchema"]["required"], json!(["symbol", "new_name"]));
        assert_eq!(rename["inputSchema"]["properties"]["keep_wire"]["type"], "boolean");
        let missing = handle(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rename","arguments":{"symbol":"f"}}}"#).unwrap();
        assert_eq!(missing["error"]["code"], -32602);
        let flag = handle(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"refs","arguments":{"symbol":"f","path":"--write"}}}"#).unwrap();
        assert_eq!(flag["error"]["code"], -32602);
    }

    #[test]
    fn an_unknown_method_is_an_error() {
        let r = handle(r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#).unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }
}
