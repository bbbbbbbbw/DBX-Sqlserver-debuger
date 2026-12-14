use crate::instrumenter::{instrument_tsql, parse_procedure, ParsedProcedure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tiberius::{AuthMethod, Client, Config};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct ConnConfig {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub password: String,
    pub trust_cert: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugEvent {
    pub id: u64,
    pub event: String,
    pub payload: Value,
}

#[derive(Debug)]
enum ControlCmd {
    StepOver,
    Continue,
    ToggleBreakpoint { line: usize, enabled: bool },
    SkipTo { target_line: usize },
    Stop,
}

struct SessionState {
    cmd_tx: mpsc::UnboundedSender<ControlCmd>,
    events: Arc<Mutex<VecDeque<DebugEvent>>>,
}

#[derive(Deserialize)]
pub struct StartDebugRequest {
    #[serde(rename = "connectionId")]
    pub connection_id: String,
    #[serde(default)]
    pub database: Option<String>,
    pub sql: String,
    #[serde(default)]
    pub breakpoints: Vec<usize>,
    #[serde(rename = "rollbackSandbox", default = "default_true")]
    pub rollback_sandbox: bool,
    #[serde(rename = "stopOnEntry", default = "default_true")]
    pub stop_on_entry: bool,
    #[serde(rename = "paramValues", default)]
    pub param_values: HashMap<String, String>,
}

fn default_true() -> bool {
    true
}

fn push_event(
    events: &Arc<Mutex<VecDeque<DebugEvent>>>,
    counter: &Arc<Mutex<u64>>,
    event: &str,
    payload: Value,
) {
    let mut id_guard = counter.lock().unwrap();
    let id = *id_guard;
    *id_guard += 1;
    let mut q = events.lock().unwrap();
    if q.len() >= 500 {
        q.pop_front();
    }
    q.push_back(DebugEvent {
        id,
        event: event.to_string(),
        payload,
    });
}

async fn exec_drain(client: &mut Client<Compat<TcpStream>>, sql: String) -> Result<(), String> {
    let stream = client
        .simple_query(sql)
        .await
        .map_err(|e| e.to_string())?;
    let _ = stream.into_results().await.map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Clone)]
pub struct DebuggerEngine {
    connections: Arc<Mutex<HashMap<String, ConnConfig>>>,
    sessions: Arc<Mutex<HashMap<String, SessionState>>>,
}

impl DebuggerEngine {
    pub fn new() -> Self {
        Self {
            connections: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn connect_tds(cfg: &ConnConfig) -> Result<Client<Compat<TcpStream>>, String> {
        let mut tcfg = Config::new();
        tcfg.host(&cfg.host);
        tcfg.port(cfg.port);
        tcfg.database(&cfg.database);
        tcfg.authentication(AuthMethod::sql_server(&cfg.username, &cfg.password));
        if cfg.trust_cert {
            tcfg.trust_cert();
        }
        let tcp = TcpStream::connect(tcfg.get_addr())
            .await
            .map_err(|e| format!("TCP connect failed ({}:{}): {}", cfg.host, cfg.port, e))?;
        tcp.set_nodelay(true).ok();
        Client::connect(tcfg, tcp.compat_write())
            .await
            .map_err(|e| format!("SQL Server TDS login failed: {}", e))
    }

    pub fn parse_conn_params(params: &Value) -> Result<(String, ConnConfig), String> {
        let conn = &params["connection"];
        let runtime = &params["runtime"];
        let id = conn["id"]
            .as_str()
            .ok_or_else(|| "missing connection.id".to_string())?
            .to_string();

        // 优先使用 DBX 隧道或代理映射后的 runtime.host / runtime.port
        let host = runtime["host"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| conn["host"].as_str())
            .unwrap_or("127.0.0.1")
            .to_string();
        let port = runtime["port"]
            .as_u64()
            .or_else(|| conn["port"].as_u64())
            .unwrap_or(1433) as u16;
        let database = conn["database"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("master")
            .to_string();
        let name = conn["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("{}:{}/{}", host, port, database));
        let username = conn["username"].as_str().unwrap_or("").to_string();
        let password = conn["password"].as_str().unwrap_or("").to_string();
        let trust_cert = conn["externalConfig"]["trust_cert"]
            .as_bool()
            .or_else(|| conn["config"]["trust_cert"].as_bool())
            .unwrap_or(true);

        Ok((
            id,
            ConnConfig {
                name,
                host,
                port,
                database,
                username,
                password,
                trust_cert,
            },
        ))
    }

    pub async fn test_connection(&self, params: &Value) -> Result<Value, String> {
        let (_, cfg) = Self::parse_conn_params(params)?;
        let mut client = Self::connect_tds(&cfg).await?;
        let rows = client
            .simple_query("SELECT @@VERSION AS ver")
            .await
            .map_err(|e| e.to_string())?
            .into_first_result()
            .await
            .map_err(|e| e.to_string())?;
        let version = rows
            .first()
            .and_then(|r| r.get::<&str, _>(0))
            .unwrap_or("SQL Server")
            .lines()
            .next()
            .unwrap_or("SQL Server");
        Ok(json!({ "success": true, "message": format!("Connected: {}", version) }))
    }

    pub async fn open_connection(&self, params: &Value) -> Result<Value, String> {
        let (id, cfg) = Self::parse_conn_params(params)?;
        let mut client = Self::connect_tds(&cfg).await?;
        exec_drain(&mut client, "SELECT 1".to_string()).await?;
        self.connections.lock().unwrap().insert(id.clone(), cfg);
        Ok(json!({ "connected": true, "connectionId": id }))
    }

    pub fn close_connection(&self, params: &Value) -> Value {
        if let Some(id) = params["connection"]["id"].as_str() {
            self.connections.lock().unwrap().remove(id);
        }
        json!({ "disconnected": true })
    }

    /// 返回当前 Sidecar 内所有已打开的调试连接（脱敏，供新打开的右键工作台页签共享绑定）
    pub fn list_connections(&self) -> Value {
        let guard = self.connections.lock().unwrap();
        let mut items: Vec<Value> = guard
            .iter()
            .map(|(id, cfg)| {
                json!({
                    "id": id,
                    "name": cfg.name,
                    "host": cfg.host,
                    "port": cfg.port,
                    "database": cfg.database
                })
            })
            .collect();
        items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        json!({ "connections": items })
    }

    pub fn parse_proc(&self, sql: &str) -> ParsedProcedure {
        parse_procedure(sql)
    }

    pub async fn fetch_proc_definition(&self, params: &Value) -> Result<Value, String> {
        let conn_id = params["connectionId"]
            .as_str()
            .ok_or_else(|| "missing connectionId".to_string())?;
        let proc_name = params["procName"]
            .as_str()
            .ok_or_else(|| "missing procName".to_string())?;
        let database = params["database"].as_str().filter(|s| !s.is_empty());

        let cfg = self
            .connections
            .lock()
            .unwrap()
            .get(conn_id)
            .cloned()
            .ok_or_else(|| "Connection not found".to_string())?;

        let mut client = Self::connect_tds(&cfg).await?;

        // 白名单校验数据库名：只允许字母数字、下划线、方括号、连字符
        if let Some(db) = database {
            let db_re = Regex::new(r"^[\w\[\]\-]+$").unwrap();
            if !db_re.is_match(db) {
                return Err(format!("Invalid database name: {}", db));
            }
            exec_drain(&mut client, format!("USE [{}]", db.replace(']', ""))).await?;
        }

        // 白名单校验过程名：只允许 [schema].[name] 或 schema.name 格式
        let name_re = Regex::new(r"^[\w\[\].]+$").unwrap();
        if !name_re.is_match(proc_name) {
            return Err(format!("Invalid procedure name: {}", proc_name));
        }
        let safe_name = proc_name.replace('\'', "''");
        let sql = format!(
            "SELECT OBJECT_DEFINITION(OBJECT_ID(N'{}')) AS def_sql",
            safe_name
        );

        let rows = client
            .simple_query(sql)
            .await
            .map_err(|e| e.to_string())?
            .into_first_result()
            .await
            .map_err(|e| e.to_string())?;

        let def_sql = rows
            .first()
            .and_then(|r| r.get::<&str, _>(0))
            .map(|s| s.to_string());

        match def_sql {
            Some(sql) => Ok(json!({ "sql": sql })),
            None => Ok(json!({ "sql": null })),
        }
    }

    pub fn start_session(&self, req: StartDebugRequest) -> Result<Value, String> {
        let mut cfg = self
            .connections
            .lock()
            .unwrap()
            .get(&req.connection_id)
            .cloned()
            .ok_or_else(|| "Debug connection is not open. Please connect first.".to_string())?;

        // 如果从特定数据库的存储过程右键进入，自动切换到该数据库执行调试
        if let Some(ref db_override) = req.database {
            let trimmed = db_override.trim();
            if !trimmed.is_empty() {
                cfg.database = trimmed.to_string();
            }
        }

        let session_id = Uuid::new_v4().simple().to_string()[..12].to_string();
        let instrumented = instrument_tsql(
            &req.sql,
            &session_id,
            req.rollback_sandbox,
            &req.param_values,
        );

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ControlCmd>();
        let events = Arc::new(Mutex::new(VecDeque::<DebugEvent>::new()));
        let next_event_id = Arc::new(Mutex::new(1u64));

        self.sessions.lock().unwrap().insert(
            session_id.clone(),
            SessionState {
                cmd_tx,
                events: events.clone(),
            },
        );

        let sid_ctrl = session_id.clone();
        let state_table = instrumented.state_table.clone();
        let print_table = instrumented.print_table.clone();
        let exec_sql = instrumented.sql.clone();
        let step_lines = instrumented.step_lines.clone();
        let tracked_vars = instrumented.tracked_vars.clone();
        let sessions_ref = self.sessions.clone();
        let target_db = cfg.database.clone();

        tokio::spawn(async move {
            let mut ctrl = match Self::connect_tds(&cfg).await {
                Ok(c) => c,
                Err(e) => {
                    push_event(
                        &events,
                        &next_event_id,
                        "debugger/error",
                        json!({ "sessionId": sid_ctrl, "message": e }),
                    );
                    return;
                }
            };

            let mut init_sql = format!(
                "IF OBJECT_ID('tempdb..{tbl}') IS NOT NULL DROP TABLE {tbl};
                 CREATE TABLE {tbl} (seq INT PRIMARY KEY, line INT NOT NULL, vars_json NVARCHAR(MAX));
                 IF OBJECT_ID('tempdb..{ptbl}') IS NOT NULL DROP TABLE {ptbl};
                 CREATE TABLE {ptbl} (id INT IDENTITY PRIMARY KEY, line_no INT NOT NULL, msg NVARCHAR(MAX));
                 EXEC sp_getapplock @Resource='dbx_dbg_{sid}_seq_1', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;",
                tbl = state_table,
                ptbl = print_table,
                sid = sid_ctrl
            );
            if req.stop_on_entry {
                init_sql.push_str(&format!(
                    "\nEXEC sp_getapplock @Resource='dbx_dbg_{}_step', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;",
                    sid_ctrl
                ));
            }
            for bp in &req.breakpoints {
                init_sql.push_str(&format!(
                    "\nEXEC sp_getapplock @Resource='dbx_dbg_{}_bp_{}', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;",
                    sid_ctrl, bp
                ));
            }

            if let Err(e) = exec_drain(&mut ctrl, init_sql).await {
                push_event(
                    &events,
                    &next_event_id,
                    "debugger/error",
                    json!({ "sessionId": sid_ctrl, "message": e }),
                );
                return;
            }

            let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Result<usize, String>>();
            let cfg_exec = cfg.clone();
            let exec_handle = tokio::spawn(async move {
                match Self::connect_tds(&cfg_exec).await {
                    Ok(mut debuggee) => match debuggee.simple_query(exec_sql).await {
                        Ok(stream) => match stream.into_results().await {
                            Ok(result_sets) => {
                                let total_rows: usize = result_sets.iter().map(|rs| rs.len()).sum();
                                let _ = done_tx.send(Ok(total_rows));
                            }
                            Err(e) => {
                                let _ = done_tx.send(Err(e.to_string()));
                            }
                        },
                        Err(e) => {
                            let _ = done_tx.send(Err(e.to_string()));
                        }
                    },
                    Err(e) => {
                        let _ = done_tx.send(Err(e));
                    }
                }
            });

            let mut last_seen_seq: i32 = 0;
            let mut last_seen_print_id: i32 = 0;
            let mut current_lock_seq: i32 = 1;
            let mut active_breakpoints = req.breakpoints.iter().copied().collect::<std::collections::HashSet<usize>>();
            let mut skip_target: Option<usize> = None;
            // _step 锁是否由 ctrl 持有。sp_getapplock 对同一会话会叠加引用计数，必须避免重复获取
            let mut step_held: bool = req.stop_on_entry;
            let mut poll_interval = tokio::time::interval(Duration::from_millis(80));

            loop {
                tokio::select! {
                    _ = poll_interval.tick() => {
                        // 轮询变量快照表
                        let poll_sql = format!(
                            "SELECT TOP 1 seq, line, vars_json FROM {tbl} WITH (NOLOCK) WHERE seq > {last} ORDER BY seq ASC",
                            tbl = state_table,
                            last = last_seen_seq
                        );
                        let mut need_restore_bps: Option<usize> = None;
                        if let Ok(stream) = ctrl.simple_query(poll_sql).await {
                            if let Ok(rows) = stream.into_first_result().await {
                                if let Some(row) = rows.first() {
                                    let seq = row.get::<i32, _>(0).unwrap_or(0);
                                    let line = row.get::<i32, _>(1).unwrap_or(0);
                                    let vars_raw = row.get::<&str, _>(2).unwrap_or("{}");
                                    let vars_val: Value = serde_json::from_str(vars_raw)
                                        .unwrap_or_else(|_| json!({ "_raw": vars_raw }));
                                    eprintln!("[poll] row seq={} line={} held_seq_lock={}", seq, line, current_lock_seq);
                                    last_seen_seq = seq;
                                    current_lock_seq = seq;
                                    push_event(
                                        &events,
                                        &next_event_id,
                                        "debugger/paused",
                                        json!({
                                            "sessionId": sid_ctrl,
                                            "seq": seq,
                                            "line": line,
                                            "vars": vars_val
                                        }),
                                    );
                                    // skipTo 到达目标行：记录需要恢复（stream 释放后再执行 exec_drain）
                                    if let Some(target) = skip_target {
                                        if line as usize == target {
                                            skip_target = None;
                                            need_restore_bps = Some(target);
                                        }
                                    }
                                }
                            }
                        }
                        // stream 已释放，安全地操作 ctrl
                        if let Some(target) = need_restore_bps {
                            let mut restore_sql = format!(
                                "EXEC sp_releaseapplock @Resource='dbx_dbg_{}_bp_{}', @LockOwner='Session';\n",
                                sid_ctrl, target
                            );
                            for &bp in &active_breakpoints {
                                restore_sql.push_str(&format!(
                                    "EXEC sp_getapplock @Resource='dbx_dbg_{}_bp_{}', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;\n",
                                    sid_ctrl, bp
                                ));
                            }
                            let _ = exec_drain(&mut ctrl, restore_sql).await;
                        }
                        // 轮询 PRINT 输出表
                        let print_poll_sql = format!(
                            "SELECT TOP 10 id, line_no, msg FROM {ptbl} WITH (NOLOCK) WHERE id > {last} ORDER BY id ASC",
                            ptbl = print_table,
                            last = last_seen_print_id
                        );
                        if let Ok(stream) = ctrl.simple_query(print_poll_sql).await {
                            if let Ok(rows) = stream.into_first_result().await {
                                for row in &rows {
                                    let pid = row.get::<i32, _>(0).unwrap_or(0);
                                    let pline = row.get::<i32, _>(1).unwrap_or(0);
                                    let msg = row.get::<&str, _>(2).unwrap_or("").to_string();
                                    last_seen_print_id = last_seen_print_id.max(pid);
                                    push_event(
                                        &events,
                                        &next_event_id,
                                        "debugger/print",
                                        json!({
                                            "sessionId": sid_ctrl,
                                            "line": pline,
                                            "message": msg
                                        }),
                                    );
                                }
                            }
                        }
                    }
                    Some(exec_res) = done_rx.recv() => {
                        match exec_res {
                            Ok(row_count) => {
                                push_event(
                                    &events,
                                    &next_event_id,
                                    "debugger/finished",
                                    json!({
                                        "sessionId": sid_ctrl,
                                        "status": "ok",
                                        "rowCount": row_count,
                                        "rolledBack": req.rollback_sandbox
                                    }),
                                );
                            }
                            Err(err_msg) => {
                                push_event(
                                    &events,
                                    &next_event_id,
                                    "debugger/error",
                                    json!({
                                        "sessionId": sid_ctrl,
                                        "message": err_msg
                                    }),
                                );
                            }
                        }
                        break;
                    }
                    Some(cmd) = cmd_rx.recv() => {
                        match cmd {
                            ControlCmd::StepOver => {
                                let next_seq = current_lock_seq + 1;
                                let mut sql = String::new();
                                if !step_held {
                                    sql.push_str(&format!(
                                        "EXEC sp_getapplock @Resource='dbx_dbg_{}_step', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;\n",
                                        sid_ctrl
                                    ));
                                }
                                sql.push_str(&format!(
                                    "EXEC sp_getapplock @Resource='dbx_dbg_{s}_seq_{n}', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;
                                     EXEC sp_releaseapplock @Resource='dbx_dbg_{s}_seq_{c}', @LockOwner='Session';",
                                    s = sid_ctrl, n = next_seq, c = current_lock_seq
                                ));
                                match exec_drain(&mut ctrl, sql).await {
                                    Ok(_) => step_held = true,
                                    Err(e) => eprintln!("[stepOver] FAILED: {}", e),
                                }
                                current_lock_seq = next_seq;
                            }
                            ControlCmd::Continue => {
                                let next_seq = current_lock_seq + 1;
                                let mut sql = String::new();
                                if step_held {
                                    sql.push_str(&format!(
                                        "EXEC sp_releaseapplock @Resource='dbx_dbg_{}_step', @LockOwner='Session';\n",
                                        sid_ctrl
                                    ));
                                }
                                sql.push_str(&format!(
                                    "EXEC sp_getapplock @Resource='dbx_dbg_{s}_seq_{n}', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;
                                     EXEC sp_releaseapplock @Resource='dbx_dbg_{s}_seq_{c}', @LockOwner='Session';",
                                    s = sid_ctrl, n = next_seq, c = current_lock_seq
                                ));
                                match exec_drain(&mut ctrl, sql).await {
                                    Ok(_) => step_held = false,
                                    Err(e) => eprintln!("[continue] FAILED: {}", e),
                                }
                                current_lock_seq = next_seq;
                            }
                            ControlCmd::ToggleBreakpoint { line, enabled } => {
                                // 仅在集合真正变化时加/放锁，避免引用计数叠加
                                let sql = if enabled {
                                    if active_breakpoints.insert(line) {
                                        Some(format!(
                                            "EXEC sp_getapplock @Resource='dbx_dbg_{}_bp_{}', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;",
                                            sid_ctrl, line
                                        ))
                                    } else { None }
                                } else if active_breakpoints.remove(&line) {
                                    Some(format!(
                                        "EXEC sp_releaseapplock @Resource='dbx_dbg_{}_bp_{}', @LockOwner='Session';",
                                        sid_ctrl, line
                                    ))
                                } else { None };
                                if let Some(sql) = sql {
                                    let _ = exec_drain(&mut ctrl, sql).await;
                                }
                            }
                            ControlCmd::SkipTo { target_line } => {
                                eprintln!("[skipTo] target={}, active_bps={:?}, current_lock_seq={}", target_line, active_breakpoints, current_lock_seq);
                                // 一次性释放所有活跃断点锁 + step 锁，只在 target_line 加锁
                                let next_seq = current_lock_seq + 1;
                                // 注意：不能 DELETE 状态表——被调试会话在沙箱事务中插入的行未提交，
                                // DELETE 会等其行锁，而被调试会话又在等 ctrl 持有的 seq 锁，形成死锁。
                                // 轮询按 seq > last_seen_seq 读取，本身不会拿到旧记录。
                                let mut sql = String::new();
                                if step_held {
                                    sql.push_str(&format!(
                                        "EXEC sp_releaseapplock @Resource='dbx_dbg_{}_step', @LockOwner='Session';\n",
                                        sid_ctrl
                                    ));
                                }
                                for &bp in &active_breakpoints {
                                    sql.push_str(&format!(
                                        "EXEC sp_releaseapplock @Resource='dbx_dbg_{}_bp_{}', @LockOwner='Session';\n",
                                        sid_ctrl, bp
                                    ));
                                }
                                sql.push_str(&format!(
                                    "EXEC sp_getapplock @Resource='dbx_dbg_{}_bp_{}', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;\n",
                                    sid_ctrl, target_line
                                ));
                                sql.push_str(&format!(
                                    "EXEC sp_getapplock @Resource='dbx_dbg_{}_seq_{}', @LockMode='Exclusive', @LockOwner='Session', @LockTimeout=5000;\n",
                                    sid_ctrl, next_seq
                                ));
                                sql.push_str(&format!(
                                    "EXEC sp_releaseapplock @Resource='dbx_dbg_{}_seq_{}', @LockOwner='Session';",
                                    sid_ctrl, current_lock_seq
                                ));
                                eprintln!("[skipTo] executing SQL batch...");
                                match exec_drain(&mut ctrl, sql).await {
                                    Ok(_) => {
                                        eprintln!("[skipTo] SQL batch executed successfully");
                                        step_held = false;
                                        current_lock_seq = next_seq;
                                        skip_target = Some(target_line);
                                    }
                                    Err(e) => {
                                        eprintln!("[skipTo] SQL batch FAILED: {}", e);
                                        push_event(
                                            &events,
                                            &next_event_id,
                                            "debugger/commandFailed",
                                            json!({ "sessionId": sid_ctrl, "command": "skipTo", "message": e }),
                                        );
                                    }
                                }
                            }
                            ControlCmd::Stop => {
                                exec_handle.abort();
                                push_event(
                                    &events,
                                    &next_event_id,
                                    "debugger/finished",
                                    json!({
                                        "sessionId": sid_ctrl,
                                        "status": "stopped",
                                        "rolledBack": req.rollback_sandbox
                                    }),
                                );
                                break;
                            }
                        }
                    }
                }
            }

            let cleanup_sql = format!(
                "IF OBJECT_ID('tempdb..{tbl}') IS NOT NULL DROP TABLE {tbl};
                 IF OBJECT_ID('tempdb..{ptbl}') IS NOT NULL DROP TABLE {ptbl};",
                tbl = state_table,
                ptbl = print_table
            );
            let _ = exec_drain(&mut ctrl, cleanup_sql).await;

            tokio::time::sleep(Duration::from_secs(15)).await;
            sessions_ref.lock().unwrap().remove(&sid_ctrl);
        });

        Ok(json!({
            "sessionId": session_id,
            "database": target_db,
            "stepLines": step_lines,
            "trackedVars": tracked_vars
        }))
    }

    pub fn send_command(&self, method: &str, params: &Value) -> Result<Value, String> {
        let sid = params["sessionId"]
            .as_str()
            .ok_or_else(|| "missing sessionId".to_string())?;
        let sessions = self.sessions.lock().unwrap();
        let state = sessions
            .get(sid)
            .ok_or_else(|| "Debug session not found or already closed".to_string())?;

        let cmd = match method {
            "debugger/stepOver" => ControlCmd::StepOver,
            "debugger/continue" => ControlCmd::Continue,
            "debugger/stop" => ControlCmd::Stop,
            "debugger/skipTo" => ControlCmd::SkipTo {
                target_line: params["line"].as_u64().unwrap_or(0) as usize,
            },
            "debugger/toggleBreakpoint" => ControlCmd::ToggleBreakpoint {
                line: params["line"].as_u64().unwrap_or(0) as usize,
                enabled: params["enabled"].as_bool().unwrap_or(false),
            },
            _ => return Err(format!("Unsupported command: {}", method)),
        };

        state
            .cmd_tx
            .send(cmd)
            .map_err(|_| "Debug session controller is no longer running".to_string())?;
        Ok(json!({ "ok": true }))
    }

    pub fn poll_events(&self, params: &Value) -> Result<Value, String> {
        let sid = params["sessionId"]
            .as_str()
            .ok_or_else(|| "missing sessionId".to_string())?;
        let after_id = params["afterId"].as_u64().unwrap_or(0);

        let sessions = self.sessions.lock().unwrap();
        let Some(state) = sessions.get(sid) else {
            return Ok(json!({ "events": [], "active": false }));
        };

        let queue = state.events.lock().unwrap();
        let matched: Vec<DebugEvent> = queue
            .iter()
            .filter(|e| e.id > after_id)
            .cloned()
            .collect();

        Ok(json!({ "events": matched, "active": true }))
    }
}
