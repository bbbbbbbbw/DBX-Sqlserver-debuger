mod engine;
mod instrumenter;

use engine::{DebuggerEngine, StartDebugRequest};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

const PLUGIN_ID: &str = "io.github.dev.mssql-tsql-debugger";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

async fn write_response(stdout: &Arc<Mutex<tokio::io::Stdout>>, payload: Value) {
    let mut line = match serde_json::to_string(&payload) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[mssql-debugger] serialize response error: {}", e);
            return;
        }
    };
    line.push('\n');
    let mut guard = stdout.lock().await;
    if let Err(e) = guard.write_all(line.as_bytes()).await {
        eprintln!("[mssql-debugger] stdout write error: {}", e);
        return;
    }
    let _ = guard.flush().await;
}

fn ok_rpc(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn err_rpc(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

async fn dispatch(engine: DebuggerEngine, method: String, params: Value) -> Result<Value, (i64, String)> {
    match method.as_str() {
        "plugin/initialize" => Ok(json!({
            "protocolVersion": 1,
            "capabilities": [],
            "plugin": {
                "id": PLUGIN_ID,
                "version": PLUGIN_VERSION
            }
        })),
        "plugin/shutdown" => Ok(json!({ "ok": true })),
        "connection/test" => engine
            .test_connection(&params)
            .await
            .map_err(|e| (-32000, e)),
        "connection/connect" => engine
            .open_connection(&params)
            .await
            .map_err(|e| (-32000, e)),
        "connection/disconnect" => Ok(engine.close_connection(&params)),
        "debugger/listConnections" => Ok(engine.list_connections()),
        "debugger/parseProcedure" => {
            let sql = params["sql"].as_str().unwrap_or("");
            let parsed = engine.parse_proc(sql);
            serde_json::to_value(parsed).map_err(|e| (-32603, e.to_string()))
        }
        "debugger/analyzeLines" => {
            let sql = params["sql"].as_str().unwrap_or("");
            let result = crate::instrumenter::instrument_tsql(sql, "preview", false, &std::collections::HashMap::new());
            Ok(json!({ "stepLines": result.step_lines }))
        }
        "debugger/start" => {
            let req: StartDebugRequest = serde_json::from_value(params)
                .map_err(|e| (-32602, format!("Invalid start params: {}", e)))?;
            engine.start_session(req).map_err(|e| (-32000, e))
        }
        "debugger/stepOver"
        | "debugger/continue"
        | "debugger/stop"
        | "debugger/skipTo"
        | "debugger/toggleBreakpoint" => engine
            .send_command(&method, &params)
            .map_err(|e| (-32000, e)),
        "debugger/poll" => engine.poll_events(&params).map_err(|e| (-32000, e)),
        "debugger/fetchProcedure" => engine
            .fetch_proc_definition(&params)
            .await
            .map_err(|e| (-32000, e)),
        _ => Err((-32601, format!("Method not found: {}", method))),
    }
}

#[tokio::main]
async fn main() {
    let stdin = tokio::io::stdin();
    let stdout = Arc::new(Mutex::new(tokio::io::stdout()));
    let engine = DebuggerEngine::new();
    let mut lines = BufReader::new(stdin).lines();

    eprintln!("[mssql-debugger] Sidecar v{} started (stdio-jsonl)", PLUGIN_VERSION);

    while let Ok(Some(raw_line)) = lines.next_line().await {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[mssql-debugger] invalid JSON input: {}", e);
                continue;
            }
        };

        let id = req.get("id").cloned();
        let Some(method) = req.get("method").and_then(|m| m.as_str()).map(String::from) else {
            if let Some(req_id) = id {
                write_response(&stdout, err_rpc(req_id, -32600, "Missing JSON-RPC method")).await;
            }
            continue;
        };
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let engine_clone = engine.clone();
        let stdout_clone = stdout.clone();
        tokio::spawn(async move {
            let result = dispatch(engine_clone, method, params).await;
            if let Some(req_id) = id {
                let resp = match result {
                    Ok(val) => ok_rpc(req_id, val),
                    Err((code, msg)) => err_rpc(req_id, code, msg),
                };
                write_response(&stdout_clone, resp).await;
            }
        });
    }
}
