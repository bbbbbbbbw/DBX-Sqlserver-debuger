const DEFAULT_SCRIPT = [
  "DECLARE @i INT = 1, @total INT = 0, @tag NVARCHAR(32) = N'init';",
  "WHILE @i <= 4",
  "BEGIN",
  "    SET @total = @total + @i * 10;",
  "    SET @tag = N'step_' + CAST(@i AS NVARCHAR(10));",
  "    SET @i = @i + 1;",
  "END;",
  "SELECT @total AS FinalTotal, @tag AS FinalTag;"
].join("\n");

let sourceText = DEFAULT_SCRIPT;
let breakpoints = new Set([4]);
let currentLine = null;
let sessionId = null;
let debugConnectionId = null;
let sourceConnectionId = null; // 右键来源的原始 MSSQL 连接，用于 queryData
let targetDatabase = null;
let openConnections = [];
let editMode = false;
let lastEventId = 0;
let pollTimer = null;
let parsedParams = [];
let paramValues = {};
let currentVars = {};
let prevVars = {};
let stepLines = [];        // 后端返回的可步进行号列表
let stepLineSet = new Set(); // stepLines 的 Set 形式，用于 O(1) 查询
let tempBreakpoint = null; // 跳过循环时的目标行标记（仅用于 UI 提示，锁的释放由后端 skipTo 完成）

// 预分析当前 sourceText，获取可打断点的行号（无需 DB 连接）
let _analyzeTimer = null;
function scheduleAnalyzeLines() {
  clearTimeout(_analyzeTimer);
  _analyzeTimer = setTimeout(async () => {
    if (!window.dbxPlugin) return;
    try {
      const res = await window.dbxPlugin.invoke("debugger/analyzeLines", { sql: sourceText });
      stepLines = res.stepLines || [];
      stepLineSet = new Set(stepLines);
      renderCodeView();
    } catch {
      // analyzeLines 失败时不影响功能，保持原 stepLines
    }
  }, 300);
}

// 调用栈：每帧保存父会话快照，用于 stepInto 返回
let callStack = [];

const $ = (id) => document.getElementById(id);

// ─── T-SQL 语法高亮 ───────────────────────────────────────────────────────────
const TSQL_KEYWORDS = new Set(
  "SELECT FROM WHERE UPDATE INSERT DELETE SET DECLARE BEGIN END IF ELSE WHILE RETURN EXEC EXECUTE CREATE ALTER PROCEDURE PROC AS WITH JOIN LEFT RIGHT INNER OUTER ON AND OR NOT NULL IS IN EXISTS CASE WHEN THEN INTO VALUES GROUP ORDER BY HAVING DISTINCT TOP CAST CONVERT ISNULL COALESCE TRY CATCH THROW RAISERROR PRINT MERGE OUTPUT CONTINUE BREAK GOTO TRUNCATE DROP TABLE INDEX VIEW FUNCTION TRIGGER DATABASE USE GO"
  .split(" ")
);

function escHtml(s) {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

function highlightTsql(text) {
  if (!text) return "&nbsp;";
  let result = "";
  let i = 0;
  const len = text.length;

  while (i < len) {
    // 1. 行内注释 --
    if (text[i] === "-" && text[i + 1] === "-") {
      result += `<span class="tok-cmt">${escHtml(text.slice(i))}</span>`;
      break;
    }
    // 2. 字符串 '...'（处理 '' 转义）
    if (text[i] === "'") {
      let j = i + 1;
      while (j < len) {
        if (text[j] === "'" && text[j + 1] === "'") { j += 2; continue; }
        if (text[j] === "'") { j++; break; }
        j++;
      }
      result += `<span class="tok-str">${escHtml(text.slice(i, j))}</span>`;
      i = j;
      continue;
    }
    // 3. 系统变量 @@
    if (text[i] === "@" && text[i + 1] === "@") {
      let j = i + 2;
      while (j < len && /[\w]/.test(text[j])) j++;
      result += `<span class="tok-sysvar">${escHtml(text.slice(i, j))}</span>`;
      i = j;
      continue;
    }
    // 4. 用户变量 @
    if (text[i] === "@") {
      let j = i + 1;
      while (j < len && /[\w]/.test(text[j])) j++;
      result += `<span class="tok-var">${escHtml(text.slice(i, j))}</span>`;
      i = j;
      continue;
    }
    // 5. 数字
    if (/\d/.test(text[i]) && (i === 0 || /\W/.test(text[i - 1]))) {
      let j = i;
      while (j < len && /[\d.]/.test(text[j])) j++;
      result += `<span class="tok-num">${escHtml(text.slice(i, j))}</span>`;
      i = j;
      continue;
    }
    // 6. 标识符 / 关键字
    if (/[A-Za-z_\[]/.test(text[i])) {
      let j = i;
      // 带方括号的 [name]
      if (text[j] === "[") {
        while (j < len && text[j] !== "]") j++;
        if (j < len) j++;
        result += escHtml(text.slice(i, j));
        i = j;
        continue;
      }
      while (j < len && /[\w]/.test(text[j])) j++;
      const word = text.slice(i, j);
      if (TSQL_KEYWORDS.has(word.toUpperCase())) {
        result += `<span class="tok-kw">${escHtml(word)}</span>`;
      } else {
        result += escHtml(word);
      }
      i = j;
      continue;
    }
    // 7. 其他字符原样输出
    result += escHtml(text[i]);
    i++;
  }
  return result;
}
// ─────────────────────────────────────────────────────────────────────────────

function appendLog(msg, level = "normal") {
  const row = document.createElement("div");
  row.className = "log-entry" + (level !== "normal" ? ` ${level}` : "");
  row.textContent = `[${new Date().toLocaleTimeString()}] ${msg}`;
  $("logPane").appendChild(row);
  $("logPane").scrollTop = $("logPane").scrollHeight;
}

function setStatus(state, text) {
  const badge = $("statusBadge");
  badge.className = "status-badge" + (state ? ` ${state}` : "");
  badge.textContent = text;
}

function setRunningUI(running) {
  $("btnStart").disabled = running;
  $("btnStep").disabled = !running;
  $("btnContinue").disabled = !running;
  $("btnStop").disabled = !running;
  $("btnSkipWhile").disabled = !running;
  $("btnModeToggle").disabled = running;
  $("connSelect").disabled = running;
  $("btnRefreshConn").disabled = running;
  if (!running) $("btnStepInto").disabled = true;
  $("btnStepOut").disabled = !(running && callStack.length > 0);
  if (running && editMode) {
    setEditMode(false);
  }
}

function renderConnectionSelect() {
  const sel = $("connSelect");
  sel.innerHTML = "";
  if (!openConnections.length) {
    const opt = document.createElement("option");
    opt.value = "";
    opt.textContent = "未发现已打开的调试连接";
    sel.appendChild(opt);
    debugConnectionId = null;
    return;
  }

  for (const c of openConnections) {
    const opt = document.createElement("option");
    opt.value = c.id;
    const dbDisplay = targetDatabase ? `${c.database} -> ${targetDatabase}` : c.database;
    opt.textContent = `${c.name} (${c.host}:${c.port} / ${dbDisplay})`;
    sel.appendChild(opt);
  }

  const stillExists = openConnections.some((c) => c.id === debugConnectionId);
  if (!stillExists) {
    const byDb = targetDatabase
      ? openConnections.find((c) => c.database?.toLowerCase() === targetDatabase.toLowerCase())
      : null;
    debugConnectionId = (byDb || openConnections[0]).id;
  }
  sel.value = debugConnectionId;
}

async function syncOpenConnections(silent = true) {
  try {
    const res = await window.dbxPlugin.invoke("debugger/listConnections", {});
    openConnections = Array.isArray(res?.connections) ? res.connections : [];
    renderConnectionSelect();
    if (!silent) {
      if (openConnections.length) {
        appendLog(`已同步 ${openConnections.length} 个已打开的调试连接`, "info");
      } else {
        appendLog("Sidecar 中暂无已打开的 SQL Server 调试连接，请先打开一个调试连接。", "error");
      }
    }
  } catch (err) {
    if (!silent) {
      appendLog(`同步调试连接失败: ${err.message || err}`, "error");
    }
  }
}

// ─── 计算当前语句覆盖的行范围（一条 SQL 语句可能被手工折成多行） ───────────────
// 逻辑与后端 instrumenter 的多行语句判定保持一致：
//   - 分号结尾（跳过字符串/行内注释）→ 语句结束
//   - 括号深度 > 0 时处于子查询/表达式内部，视为同一语句
//   - UPDATE/INSERT/SELECT/DELETE/MERGE 无分号结尾时进入 DML 续行模式，
//     直到顶层出现分号才结束
//   - 遇到下一个语句关键字 / BEGIN / END / DECLARE / 裸分支（IF/ELSE/WHILE）行
//     即停止（T-SQL 语句可不写分号）
const STMT_BOUNDARY_WORDS = new Set(
  "SET SELECT INSERT UPDATE DELETE MERGE EXEC EXECUTE IF ELSE WHILE PRINT RETURN THROW RAISERROR TRUNCATE OPEN FETCH CLOSE DEALLOCATE DECLARE BEGIN END BREAK CONTINUE WAITFOR GOTO"
    .split(" ")
);
const MULTILINE_DML_RE = /^\s*(UPDATE|INSERT|SELECT|DELETE|MERGE)\b/i;

function stripLineCommentSafe(s) {
  let out = "";
  let inQuote = false;
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (c === "'") { inQuote = !inQuote; out += c; continue; }
    if (!inQuote && c === "-" && s[i + 1] === "-") break;
    out += c;
  }
  return out;
}

function parenDeltaOf(s) {
  let d = 0;
  let q = false;
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (c === "'") q = !q;
    else if (!q && c === "(") d++;
    else if (!q && c === ")") d--;
  }
  return d;
}

function firstWordOf(s) {
  const m = s.match(/^\s*([A-Za-z_][A-Za-z0-9_]*)/);
  return m ? m[1].toUpperCase() : null;
}

// 返回 { start, end }（1-based 行号），当前语句从 start 行延伸到 end 行
function computeActiveRange(startLine) {
  const lines = sourceText.replace(/\r\n/g, "\n").split("\n");
  const start = startLine - 1;
  if (start < 0 || start >= lines.length) return { start: startLine, end: startLine };

  const firstStripped = stripLineCommentSafe(lines[start]).trim();
  let depth = Math.max(0, parenDeltaOf(stripLineCommentSafe(lines[start])));
  let multilineDml = MULTILINE_DML_RE.test(lines[start]) && !firstStripped.endsWith(";");
  let end = start;

  for (let i = start; i < lines.length; i++) {
    const stripped = stripLineCommentSafe(lines[i]);
    const trimmed = stripped.trim();

    if (i > start) {
      const isBlank = trimmed === "";
      const word = firstWordOf(trimmed);
      // 空行/纯注释行不终止扫描（最后统一裁剪尾部），
      // 但下一个语句关键字、BEGIN/END、DECLARE、裸分支行都属于新语句边界
      if (!isBlank && depth === 0 && !multilineDml && word && STMT_BOUNDARY_WORDS.has(word)) {
        break;
      }
    }

    end = i;

    // 顶层出现分号 → 语句在此行结束
    if (depth === 0 && trimmed.endsWith(";")) break;

    if (i > start) {
      depth = Math.max(0, depth + parenDeltaOf(stripped));
      if (multilineDml && depth === 0 && trimmed.endsWith(";")) multilineDml = false;
    }
  }

  // 裁剪尾部的空行与纯注释行，只高亮真正属于语句的行
  while (end > start) {
    const t = stripLineCommentSafe(lines[end]).trim();
    if (t === "" || t.startsWith("--")) end--;
    else break;
  }

  return { start: startLine, end: end + 1 };
}

function renderCodeView() {
  const container = $("codeView");
  container.innerHTML = "";
  const lines = sourceText.replace(/\r\n/g, "\n").split("\n");
  let activeRow = null;
  const activeRange = currentLine !== null ? computeActiveRange(currentLine) : null;

  lines.forEach((text, index) => {
    const lineNo = index + 1;
    const inRange = activeRange !== null && lineNo >= activeRange.start && lineNo <= activeRange.end;
    const row = document.createElement("div");
    row.className = "code-line" + (inRange ? " active" : "");

    const canBreak = stepLineSet.size === 0 || stepLineSet.has(lineNo);
    const gutter = document.createElement("div");
    gutter.className = "gutter" + (canBreak ? "" : " no-bp");
    gutter.title = canBreak ? "点击切换断点" : "此行无可执行语句（BEGIN/END/注释等）";
    gutter.innerHTML = `<span class="bp-dot ${breakpoints.has(lineNo) ? "on" : ""}"></span><span>${lineNo}</span>`;
    gutter.onclick = () => toggleBreakpoint(lineNo);

    const code = document.createElement("div");
    code.className = "code-text";
    code.innerHTML = highlightTsql(text);

    row.append(gutter, code);
    container.appendChild(row);

    if (activeRange !== null && lineNo === activeRange.start) {
      activeRow = row;
    }
  });

  // 等 DOM 渲染完成后再滚动，确保元素位置已计算
  if (activeRow) {
    requestAnimationFrame(() => {
      activeRow.scrollIntoView({ block: "center", behavior: "smooth" });
    });
  }
}

function renderVars(vars) {
  const pane = $("varsPane");
  const entries = Object.entries(vars || {});
  if (!entries.length) {
    pane.innerHTML = `<div class="empty-hint">当前作用域暂无可观测标量变量</div>`;
    return;
  }
  pane.innerHTML = "";
  for (const [k, v] of entries) {
    const changed = prevVars.hasOwnProperty(k) && String(prevVars[k]) !== String(v);
    const row = document.createElement("div");
    row.className = "var-row" + (changed ? " var-changed" : "");
    const nameEl = document.createElement("span");
    nameEl.className = "var-name";
    nameEl.textContent = k;
    const valEl = document.createElement("span");
    valEl.className = "var-value";
    valEl.textContent = String(v);
    row.append(nameEl, valEl);
    pane.appendChild(row);
  }
}

function renderParamsPanel() {
  const header = $("paramsHeader");
  const panel = $("paramsPanel");

  const inputParams = parsedParams.filter((p) => !p.isOutput);

  if (!parsedParams.length) {
    header.classList.add("hidden");
    panel.classList.add("hidden");
    return;
  }
  header.classList.remove("hidden");
  panel.classList.remove("hidden");
  panel.innerHTML = "";

  for (const p of inputParams) {
    const row = document.createElement("div");
    row.className = "param-item";

    const label = document.createElement("span");
    label.className = "param-label";
    label.title = `${p.name} ${p.sqlType}`;
    label.textContent = p.name;

    const input = document.createElement("input");
    input.className = "param-input";
    input.placeholder = p.defaultValue || p.sqlType;
    input.value = paramValues[p.name] ?? p.defaultValue ?? "";
    input.oninput = (e) => {
      paramValues[p.name] = e.target.value;
    };

    row.append(label, input);
    panel.appendChild(row);
  }

  if (inputParams.length === 0 && parsedParams.length > 0) {
    const hint = document.createElement("div");
    hint.className = "empty-hint";
    hint.textContent = "该存储过程无入参（所有参数均为 OUTPUT）";
    panel.appendChild(hint);
  }
}

async function refreshProcedureParams() {
  try {
    const parsed = await window.dbxPlugin.invoke("debugger/parseProcedure", { sql: sourceText });
    parsedParams = parsed?.isProcedure ? parsed.params || [] : [];
    const validInputKeys = new Set(parsedParams.filter((p) => !p.isOutput).map((p) => p.name));
    for (const key of Object.keys(paramValues)) {
      if (!validInputKeys.has(key)) delete paramValues[key];
    }
    renderParamsPanel();
    if (parsed?.isProcedure && parsed.procName) {
      $("scriptTitle").textContent = `存储过程: ${parsed.procName}`;
    } else {
      $("scriptTitle").textContent = "T-SQL 调试脚本（点击行号左侧设置断点）";
    }
  } catch {
    // ignore parse error
  }
}

function setEditMode(enable) {
  editMode = enable;
  if (editMode) {
    $("codeEditor").value = sourceText;
    $("codeView").classList.add("hidden");
    $("codeEditor").classList.remove("hidden");
    $("btnModeToggle").textContent = "完成编辑（返回断点视图）";
  } else {
    sourceText = $("codeEditor").value;
    $("codeEditor").classList.add("hidden");
    $("codeView").classList.remove("hidden");
    $("btnModeToggle").textContent = "编辑脚本";
    scheduleAnalyzeLines();
    renderCodeView();
    refreshProcedureParams();
    saveUiState();
  }
}

async function saveUiState() {
  if (!window.dbxPlugin.capabilities?.storage) return;
  try {
    await window.dbxPlugin.storage.set("debugger_state", {
      sourceText,
      breakpoints: Array.from(breakpoints),
    });
  } catch {
    // ignore
  }
}

async function toggleBreakpoint(lineNo) {
  if (stepLineSet.size > 0 && !stepLineSet.has(lineNo)) {
    appendLog(`第 ${lineNo} 行无可执行语句，无法设断点`, "info");
    return;
  }
  const enabled = !breakpoints.has(lineNo);
  if (enabled) breakpoints.add(lineNo);
  else breakpoints.delete(lineNo);
  renderCodeView();
  saveUiState();

  if (sessionId) {
    try {
      await window.dbxPlugin.invoke("debugger/toggleBreakpoint", {
        sessionId,
        line: lineNo,
        enabled,
      });
    } catch (err) {
      appendLog(`切换断点失败: ${err.message || err}`, "error");
    }
  }
}

function stopPolling() {
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

function startPolling() {
  stopPolling();
  pollTimer = setInterval(async () => {
    if (!sessionId) return;
    try {
      const res = await window.dbxPlugin.invoke("debugger/poll", {
        sessionId,
        afterId: lastEventId,
      });
      for (const evt of res.events || []) {
        lastEventId = Math.max(lastEventId, evt.id);
        handleDebugEvent(evt);
      }
      if (!res.active && sessionId) {
        cleanupSession("空闲");
      }
    } catch (err) {
      appendLog(`拉取调试状态失败: ${err.message || err}`, "error");
      cleanupSession("异常中止");
    }
  }, 120);
}

// ─── 调用栈面包屑渲染 ─────────────────────────────────────────────────────────
function renderCallStack() {
  const bar = $("callStackBar");
  if (!callStack.length) {
    bar.classList.add("hidden");
    return;
  }
  bar.classList.remove("hidden");
  bar.innerHTML = "";
  callStack.forEach((frame, idx) => {
    const span = document.createElement("span");
    span.className = "call-stack-frame";
    span.textContent = frame.procName || `Frame ${idx}`;
    span.title = "点击返回此帧（将停止当前子过程）";
    span.onclick = () => returnToFrame(idx);
    bar.appendChild(span);
    const sep = document.createElement("span");
    sep.className = "call-stack-sep";
    sep.textContent = " › ";
    bar.appendChild(sep);
  });
  const cur = document.createElement("span");
  cur.style.cssText = "font-weight:600; color: var(--color-foreground, #e2e8f0)";
  cur.textContent = $("scriptTitle").textContent.replace("存储过程: ", "") || "当前";
  bar.appendChild(cur);
}

async function returnToFrame(idx) {
  // 停止当前会话，弹出到 idx 帧
  if (sessionId) {
    try { await window.dbxPlugin.invoke("debugger/stop", { sessionId }); } catch {}
  }
  stopPolling();
  // 恢复 idx 帧及其之上所有帧
  const frame = callStack[idx];
  callStack = callStack.slice(0, idx);
  restoreFrame(frame);
}

function restoreFrame(frame) {
  sourceText = frame.sourceText;
  breakpoints = new Set(frame.breakpoints);
  stepLines = frame.stepLines || [];
  stepLineSet = new Set(stepLines);
  sessionId = frame.sessionId;
  currentLine = frame.currentLine;
  currentVars = frame.vars || {};
  lastEventId = frame.lastEventId;
  renderCodeView();
  renderVars(currentVars);
  renderCallStack();
  refreshProcedureParams();
  setStatus("paused", `暂停于第 ${currentLine} 行（返回父过程）`);
  setRunningUI(true);
  // 重新启动轮询父会话事件
  startPolling();
}
// ─────────────────────────────────────────────────────────────────────────────

// ─── 检测当前行是否是 EXEC 子过程调用 ─────────────────────────────────────────
function getExecOnLine(lineNo) {
  const lines = sourceText.replace(/\r\n/g, "\n").split("\n");
  // EXEC 调用可能跨多行，从 lineNo 开始向后合并直到遇到分号
  let combined = "";
  for (let i = lineNo - 1; i < lines.length; i++) {
    combined += " " + lines[i];
    if (lines[i].includes(";")) break;
    if (i > lineNo + 10) break; // 最多看12行
  }
  combined = combined.trim();
  const m = combined.match(/^\s*EXEC(?:UTE)?\s+(?:\[?[\w]+\]?\.)?\[?([\w]+)\]?\s*([\s\S]*)/i);
  if (!m) return null;
  const name = m[1];
  if (/^(sp_|xp_)/i.test(name)) return null;
  return { procName: name, rawArgs: m[2] };
}

// 解析 EXEC 行的参数映射：@param = @value 或 @param = value
// 返回 { '@i_gantry_no': '@v_gantry_no', ... }
function parseExecArgMap(rawArgs) {
  const map = {};
  if (!rawArgs) return map;
  // 去掉 OUTPUT/OUT 修饰词，然后按顶层逗号拆分
  const clean = rawArgs
    .replace(/\bOUTPUT\b/gi, "")
    .replace(/\bOUT\b/gi, "")
    .replace(/;$/, "")
    .trim();

  // 顶层逗号拆分（不拆括号内部）
  const parts = [];
  let depth = 0, start = 0;
  for (let i = 0; i < clean.length; i++) {
    if (clean[i] === "(") depth++;
    else if (clean[i] === ")") depth--;
    else if (clean[i] === "," && depth === 0) {
      parts.push(clean.slice(start, i).trim());
      start = i + 1;
    }
  }
  parts.push(clean.slice(start).trim());

  for (const part of parts) {
    // @param = @value 或 @param = expr
    const eq = part.match(/^(@[\w]+)\s*=\s*([\s\S]+)$/i);
    if (eq) {
      map[eq[1].toLowerCase()] = eq[2].trim();
    }
  }
  return map;
}

function updateStepIntoButton() {
  const btn = $("btnStepInto");
  if (!sessionId || currentLine === null) { btn.disabled = true; return; }
  const exec = getExecOnLine(currentLine);
  btn.disabled = !exec;
}

function updateSkipWhileButton() {
  const btn = $("btnSkipWhile");
  if (!sessionId || currentLine === null) { btn.disabled = true; return; }
  btn.disabled = findLineAfterCurrentWhile() === null;
}

// 把 T-SQL 拆成关键字 token（跳过注释、字符串、[标识符]），附带行号、括号深度、是否行首
function tokenizeTsql(text) {
  const tokens = [];
  let line = 1, paren = 0, lineStart = true;
  let i = 0;
  const n = text.length;
  while (i < n) {
    const c = text[i];
    if (c === "\n") { line++; lineStart = true; i++; continue; }
    if (c === "-" && text[i + 1] === "-") {
      while (i < n && text[i] !== "\n") i++;
      continue;
    }
    if (c === "/" && text[i + 1] === "*") {
      i += 2;
      while (i < n && !(text[i] === "*" && text[i + 1] === "/")) { if (text[i] === "\n") line++; i++; }
      i += 2;
      continue;
    }
    if (c === "'") {
      i++;
      while (i < n) {
        if (text[i] === "'" && text[i + 1] === "'") { i += 2; continue; }
        if (text[i] === "'") { i++; break; }
        if (text[i] === "\n") line++;
        i++;
      }
      lineStart = false;
      continue;
    }
    if (c === "[") {
      while (i < n && text[i] !== "]") i++;
      i++;
      lineStart = false;
      continue;
    }
    if (c === "(") { paren++; lineStart = false; i++; continue; }
    if (c === ")") { paren = Math.max(0, paren - 1); lineStart = false; i++; continue; }
    if (/[A-Za-z_@#]/.test(c)) {
      let j = i;
      while (j < n && /[\w@#$]/.test(text[j])) j++;
      tokens.push({ word: text.slice(i, j).toUpperCase(), line, paren, atLineStart: lineStart });
      lineStart = false;
      i = j;
      continue;
    }
    if (!/\s/.test(c)) lineStart = false;
    i++;
  }
  return tokens;
}

const WHILE_BODY_STMT = new Set([
  "SET", "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "EXEC", "EXECUTE", "IF", "WHILE",
  "PRINT", "RETURN", "BREAK", "CONTINUE", "RAISERROR", "THROW", "FETCH", "WAITFOR",
]);

// 解析所有 WHILE 循环的范围 [{ whileLine, endLine }]
// BEGIN/END 按块配对，排除 BEGIN TRAN、CASE…END、END TRY/CATCH 等干扰
function findWhileLoops(text) {
  const tokens = tokenizeTsql(text);
  const loops = [];
  const stack = [];
  let pendingWhile = null; // { line, paren } 等待循环体的 WHILE

  for (let k = 0; k < tokens.length; k++) {
    const t = tokens[k];
    const next = tokens[k + 1]?.word;

    if (t.word === "WHILE") {
      pendingWhile = { line: t.line, paren: t.paren };
      continue;
    }
    if (t.word === "BEGIN") {
      if (["TRAN", "TRANSACTION", "DISTRIBUTED", "DIALOG", "CONVERSATION"].includes(next)) continue;
      stack.push({ type: "BLOCK", whileLine: pendingWhile ? pendingWhile.line : null });
      pendingWhile = null;
      if (next === "TRY" || next === "CATCH") k++;
      continue;
    }
    if (t.word === "CASE") {
      stack.push({ type: "CASE" });
      continue;
    }
    if (t.word === "END") {
      const blk = stack.pop();
      if (next === "TRY" || next === "CATCH") k++;
      if (blk && blk.whileLine !== null && blk.whileLine !== undefined) {
        loops.push({ whileLine: blk.whileLine, endLine: t.line });
      }
      continue;
    }
    // WHILE 不带 BEGIN 的单语句循环体：WHILE 之后新起一行、同一括号层级的语句即为循环体
    if (pendingWhile && t.line > pendingWhile.line && t.atLineStart
        && t.paren === pendingWhile.paren && WHILE_BODY_STMT.has(t.word)) {
      loops.push({ whileLine: pendingWhile.line, endLine: t.line });
      pendingWhile = null;
    }
  }
  return loops;
}

// 找到当前行所在最内层 WHILE 循环的范围（WHILE 行号与配对 END 行号）
// 不在循环内返回 null
function findCurrentWhileRange() {
  const text = sourceText.replace(/\r\n/g, "\n");
  const containing = findWhileLoops(text)
    .filter(r => currentLine >= r.whileLine && currentLine <= r.endLine)
    .sort((a, b) => b.whileLine - a.whileLine);
  return containing.length ? containing[0] : null;
}

// 找到当前行所在 WHILE 循环的结束行之后第一个可步进行
// 返回行号，找不到返回 null
function findLineAfterCurrentWhile() {
  const range = findCurrentWhileRange();
  if (!range) return null;
  const after = stepLines.filter(l => l > range.endLine).sort((a, b) => a - b);
  return after.length ? after[0] : null;
}

async function skipWhile() {
  if (!sessionId || currentLine === null) return;
  const targetLine = findLineAfterCurrentWhile();
  if (targetLine === null) {
    appendLog("循环后无可步进语句，改为继续执行", "info");
    continueRun();
    return;
  }
  appendLog(`跳过 WHILE 循环，将在第 ${targetLine} 行暂停`, "info");
  tempBreakpoint = targetLine;
  try {
    // 后端原子操作：一次性释放所有活跃断点锁 + step 锁，只在 targetLine 加 BP 锁
    const result = await window.dbxPlugin.invoke("debugger/skipTo", { sessionId, line: targetLine });
    console.log("[skipWhile] backend response:", result);
    appendLog(`[调试] skipTo 返回: ${JSON.stringify(result)}`, "info");
    setStatus("running", "跳过循环中...");
  } catch (err) {
    tempBreakpoint = null;
    console.error("[skipWhile] error:", err);
    appendLog(`跳过循环失败: ${err.message || err}`, "error");
  }
}
// ─────────────────────────────────────────────────────────────────────────────

function handleDebugEvent(evt) {
  if (evt.event === "debugger/paused") {
    currentLine = evt.payload.line;
    prevVars = currentVars;
    currentVars = evt.payload.vars || {};
    $("lineIndicator").textContent = `Line ${currentLine}`;
    setStatus("paused", `暂停于第 ${currentLine} 行`);
    renderCodeView();
    renderVars(currentVars);
    appendLog(`命中断点/单步，当前行: ${currentLine}`, "info");
    // 到达临时断点：断点锁的释放与用户断点恢复均由后端 skipTo 原子完成
    if (tempBreakpoint !== null && currentLine === tempBreakpoint) {
      tempBreakpoint = null;
      appendLog(`已到达循环后第 ${currentLine} 行，断点已恢复`, "info");
    }
    updateStepIntoButton();
    updateSkipWhileButton();
    $("btnStepOut").disabled = callStack.length === 0;
  } else if (evt.event === "debugger/finished") {
    if (callStack.length > 0) {
      // 子过程执行完毕，自动返回父过程并单步一次
      appendLog(`子过程执行完毕，返回父过程`, "info");
      const frame = callStack.pop();
      restoreFrame(frame);
      // 父过程单步放行
      window.dbxPlugin.invoke("debugger/stepOver", { sessionId: frame.sessionId }).catch(() => {});
    } else {
      const rb = evt.payload.rolledBack ? "（事务已回滚）" : "";
      appendLog(`调试结束: ${evt.payload.status}${rb}`, "info");
      cleanupSession("已完成");
    }
  } else if (evt.event === "debugger/error") {
    appendLog(`SQL 执行错误: ${evt.payload.message}`, "error");
    if (callStack.length > 0) {
      const frame = callStack.pop();
      restoreFrame(frame);
    } else {
      cleanupSession("执行报错");
    }
  } else if (evt.event === "debugger/commandFailed") {
    // 控制命令失败但会话仍停在原处，可重试或改用其他操作
    appendLog(`${evt.payload.command} 失败: ${evt.payload.message}`, "error");
    if (evt.payload.command === "skipTo") tempBreakpoint = null;
    setStatus("paused", `暂停于第 ${currentLine} 行`);
  } else if (evt.event === "debugger/print") {
    appendLog(`[PRINT] ${evt.payload.message}`, "print");
  }
}

function cleanupSession(badgeText) {
  stopPolling();
  sessionId = null;
  currentLine = null;
  prevVars = {};
  currentVars = {};
  callStack = [];
  $("lineIndicator").textContent = "-";
  setRunningUI(false);
  setStatus("", badgeText);
  renderCodeView();
  renderCallStack();
}

// ─── 进入子过程 (Step Into) ───────────────────────────────────────────────────
async function stepInto() {
  if (!sessionId || currentLine === null) return;
  const exec = getExecOnLine(currentLine);
  if (!exec) return;

  // 通过后端 sidecar 获取子过程定义，不走 queryData（插件连接不支持）
  let subSql = null;
  try {
    const res = await window.dbxPlugin.invoke("debugger/fetchProcedure", {
      connectionId: debugConnectionId,
      procName: exec.procName,
      database: targetDatabase,
    }, { timeoutMs: 15000 });
    subSql = res?.sql || null;
  } catch (err) {
    appendLog(`读取子过程 ${exec.procName} 失败: ${err.message || err}`, "error");
    return;
  }
  if (!subSql) {
    appendLog(`未找到子过程 ${exec.procName} 的定义（可能加密或无权限）`, "error");
    return;
  }

  // 解析子过程参数，通过 EXEC 行的 @param=@value 映射从 currentVars 取实参值
  let subParamValues = {};
  try {
    const parsed = await window.dbxPlugin.invoke("debugger/parseProcedure", { sql: subSql });
    if (parsed?.params) {
      // 解析当前 EXEC 行的参数映射，key 小写
      const argMap = parseExecArgMap(exec.rawArgs);
      for (const p of parsed.params) {
        if (p.isOutput) continue;
        const paramKey = p.name.toLowerCase();
        const argExpr = argMap[paramKey]; // e.g. "@v_gantry_no"
        if (argExpr) {
          // 如果实参是一个变量名，从 currentVars 里取它的当前值
          const argVarKey = argExpr.toLowerCase();
          const varVal = currentVars[argExpr] ?? currentVars[argVarKey];
          if (varVal !== undefined && varVal !== "<NULL>") {
            subParamValues[p.name] = String(varVal);
          }
          // 如果实参是字面量（非 @开头），直接作为值传入
          else if (!argExpr.startsWith("@")) {
            subParamValues[p.name] = argExpr;
          }
        }
      }
    }
  } catch {}

  // 保存当前帧
  callStack.push({
    sessionId,
    sourceText,
    breakpoints: Array.from(breakpoints),
    stepLines: Array.from(stepLines),
    currentLine,
    vars: currentVars,
    lastEventId,
    procName: $("scriptTitle").textContent.replace("存储过程: ", "") || "主脚本",
  });

  // 切换到子过程
  stopPolling();
  sourceText = subSql.replace(/\r\n/g, "\n");
  breakpoints = new Set();
  stepLines = [];
  stepLineSet = new Set();
  sessionId = null;
  currentLine = null;
  currentVars = {};
  lastEventId = 0;
  scheduleAnalyzeLines();
  renderCodeView();
  renderCallStack();
  await refreshProcedureParams();

  // 启动子过程调试会话
  try {
    setStatus("running", "启动子过程...");
    const res = await window.dbxPlugin.invoke(
      "debugger/start",
      {
        connectionId: debugConnectionId,
        database: targetDatabase,
        sql: sourceText,
        breakpoints: [],
        rollbackSandbox: $("chkRollback").checked,
        stopOnEntry: true,
        paramValues: subParamValues,
      },
      { timeoutMs: 30000 }
    );
    sessionId = res.sessionId;
    setStatus("running", "子过程运行中...");
    appendLog(`进入子过程 ${exec.procName} (会话: ${sessionId})`, "info");
    startPolling();
  } catch (err) {
    appendLog(`启动子过程调试失败: ${err.message || err}`, "error");
    // 回滚调用栈
    const frame = callStack.pop();
    restoreFrame(frame);
  }
}
// ─────────────────────────────────────────────────────────────────────────────

async function autoConnectFromSource(ctx) {
  if (!ctx?.connectionId || !ctx?.routine) return;

  await syncOpenConnections(true);
  if (openConnections.length > 0) return;

  let src = null;
  try {
    const all = await window.dbxPlugin.getConnections();
    src = Array.isArray(all) ? all.find((c) => c.id === ctx.connectionId) : null;
  } catch {
    return;
  }
  if (!src) return;

  const dbType = (src.databaseType || src.dbType || src.dialect || "").toLowerCase();
  if (!dbType.includes("mssql") && !dbType.includes("sqlserver") && dbType !== "") return;

  appendLog(`检测到源连接「${src.name}」，正在自动建立调试连接...`, "info");
  try {
    const cfg = src.external_config || src.externalConfig || {};
    const payload = {
      connection: {
        id:       ctx.connectionId + "__dbg",
        name:     (src.name || "Debug") + " [Debugger]",
        host:     src.host     || src.hostname || "",
        port:     src.port     || 1433,
        database: ctx.database || src.database || "master",
        username: src.username || src.user     || "",
        password: src.password || src.connection_secrets?.password || "",
        externalConfig: { trust_cert: cfg.trust_cert ?? true },
        config:         { trust_cert: cfg.trust_cert ?? true },
      },
      runtime: {
        host: src.runtimeHost || src.host || src.hostname || "",
        port: src.runtimePort || src.port || 1433,
      },
    };
    await window.dbxPlugin.invoke("connection/connect", payload, { timeoutMs: 15000 });
    appendLog(`调试连接已自动建立，可直接开始调试`, "info");
    await syncOpenConnections(true);
  } catch (err) {
    appendLog(
      `自动建立调试连接失败（${err.message || err}）。` +
      `请在 DBX 中手动打开一个「SQL Server 调试连接」，再点击右上角「刷新」。`,
      "error"
    );
  }
}

async function resolveConnectionAndRoutine(ctx) {
  if (ctx?.connectionId && !ctx?.routine) {
    debugConnectionId = ctx.connectionId;
    // 只有 ctx 明确携带了新的 database 字段才更新 targetDatabase，
    // 避免连接刷新等无 routine 的 context 更新把右键来源的库名清掉
    if (Object.prototype.hasOwnProperty.call(ctx, "database")) {
      targetDatabase = ctx.database || null;
    }
  }

  if (ctx?.routine) {
    targetDatabase = ctx.database || null;
    // 保存原始 MSSQL 连接 ID，用于后续 queryData（读取子过程定义等）
    sourceConnectionId = ctx.connectionId || null;
  }

  await autoConnectFromSource(ctx);
  await syncOpenConnections(true);

  if (ctx?.routine && window.dbxPlugin.capabilities?.dataApi) {
    const fullObj = ctx.schema ? `[${ctx.schema}].[${ctx.routine}]` : `[${ctx.routine}]`;
    appendLog(`正在通过 DBX 宿主读取存储过程源码: ${fullObj} (库: ${ctx.database || "默认"})`, "info");
    try {
      const res = await window.dbxPlugin.queryData({
        connectionId: ctx.connectionId,
        database: ctx.database,
        sql: `SELECT OBJECT_DEFINITION(OBJECT_ID(N'${fullObj.replace(/'/g, "''")}')) AS def_sql`,
        maxRows: 1,
      });
      const defSql = res.rows?.[0]?.[0];
      if (defSql) {
        sourceText = defSql.replace(/\r\n/g, "\n");
        breakpoints.clear();
        scheduleAnalyzeLines();
        renderCodeView();
        await refreshProcedureParams();
        appendLog(`已加载 ${fullObj}`, "info");
      } else {
        appendLog(`未读取到 ${fullObj} 的定义（可能为加密过程或缺少 VIEW DEFINITION 权限）`, "error");
      }
    } catch (err) {
      appendLog(`读取存储过程失败: ${err.message || err}`, "error");
    }
  }
}

async function startDebug() {
  if (editMode) setEditMode(false);
  if (!debugConnectionId) {
    await syncOpenConnections(true);
  }
  if (!debugConnectionId) {
    appendLog("尚未发现已打开的「SQL Server 调试连接」，请先在 DBX 中打开一个 SQL Server 调试连接后点击「刷新」。", "error");
    return;
  }

  setRunningUI(true);
  setStatus("running", "启动中...");
  lastEventId = 0;
  callStack = [];
  renderCallStack();

  try {
    const res = await window.dbxPlugin.invoke(
      "debugger/start",
      {
        connectionId: debugConnectionId,
        database: targetDatabase,
        sql: sourceText,
        breakpoints: Array.from(breakpoints),
        rollbackSandbox: $("chkRollback").checked,
        stopOnEntry: $("chkStopOnEntry").checked,
        paramValues,
      },
      { timeoutMs: 30000 }
    );
    sessionId = res.sessionId;
    stepLines = res.stepLines || [];
    stepLineSet = new Set(stepLines);
    setStatus("running", "运行中...");
    appendLog(`调试会话已启动 (ID: ${sessionId}, 数据库: ${res.database || "默认"})，可单步行数: ${stepLines.length}`, "info");
    startPolling();
  } catch (err) {
    appendLog(`启动调试失败: ${err.message || err}`, "error");
    cleanupSession("启动失败");
  }
}

async function stepOver() {
  if (!sessionId) return;
  setStatus("running", "步进中...");
  $("btnStepInto").disabled = true;
  try {
    await window.dbxPlugin.invoke("debugger/stepOver", { sessionId });
  } catch (err) {
    appendLog(`单步失败: ${err.message || err}`, "error");
  }
}

async function continueRun() {
  if (!sessionId) return;
  setStatus("running", "运行中...");
  $("btnStepInto").disabled = true;
  try {
    await window.dbxPlugin.invoke("debugger/continue", { sessionId });
  } catch (err) {
    appendLog(`继续执行失败: ${err.message || err}`, "error");
  }
}

// ─── 跳出子过程 (Step Out) ───────────────────────────────────────────────────
async function stepOut() {
  if (!sessionId || callStack.length === 0) return;
  setStatus("running", "跳出子过程中...");
  $("btnStepOut").disabled = true;
  $("btnStepInto").disabled = true;
  try {
    // 先禁用子过程内所有断点，否则 continue 会停在断点而不是跑完整个子过程
    const bpsToDisable = Array.from(breakpoints);
    for (const bp of bpsToDisable) {
      await window.dbxPlugin.invoke("debugger/toggleBreakpoint", { sessionId, line: bp, enabled: false });
    }
    // continue 让子过程一路跑到结束；finished 事件会自动触发 restoreFrame + 父过程 stepOver
    await window.dbxPlugin.invoke("debugger/continue", { sessionId });
  } catch (err) {
    appendLog(`跳出子过程失败: ${err.message || err}`, "error");
  }
}
// ─────────────────────────────────────────────────────────────────────────────

async function stopDebug() {
  if (!sessionId) return;
  try {
    await window.dbxPlugin.invoke("debugger/stop", { sessionId });
    appendLog("已发送停止指令并触发事务回滚。", "info");
  } catch (err) {
    appendLog(`停止失败: ${err.message || err}`, "error");
  } finally {
    cleanupSession("已停止");
  }
}

async function bootstrap() {
  await window.dbxPlugin.ready;

  if (window.dbxPlugin.capabilities?.storage) {
    try {
      const saved = await window.dbxPlugin.storage.get("debugger_state");
      if (saved?.sourceText) sourceText = saved.sourceText;
      if (Array.isArray(saved?.breakpoints)) breakpoints = new Set(saved.breakpoints);
    } catch {
      // ignore
    }
  }

  scheduleAnalyzeLines();
  renderCodeView();
  await refreshProcedureParams();
  await resolveConnectionAndRoutine(window.dbxPlugin.context);

  window.dbxPlugin.onContext((nextCtx) => resolveConnectionAndRoutine(nextCtx));

  $("connSelect").onchange = (e) => {
    debugConnectionId = e.target.value || null;
  };
  $("btnRefreshConn").onclick = () => syncOpenConnections(false);
  $("btnStart").onclick = startDebug;
  $("btnStep").onclick = stepOver;
  $("btnStepInto").onclick = stepInto;
  $("btnStepOut").onclick = stepOut;
  $("btnSkipWhile").onclick = skipWhile;
  $("btnContinue").onclick = continueRun;
  $("btnStop").onclick = stopDebug;
  $("btnModeToggle").onclick = () => setEditMode(!editMode);
  $("btnClearLog").onclick = () => {
    $("logPane").innerHTML = "";
  };

  window.addEventListener("keydown", (e) => {
    if (e.key === "F5" && !e.shiftKey) {
      e.preventDefault();
      if (!sessionId) startDebug();
      else continueRun();
    } else if (e.key === "F5" && e.shiftKey) {
      e.preventDefault();
      if (sessionId) stopDebug();
    } else if (e.key === "F10" && !e.shiftKey) {
      e.preventDefault();
      if (sessionId) stepOver();
    } else if (e.key === "F10" && e.shiftKey) {
      e.preventDefault();
      if (sessionId && !$("btnSkipWhile").disabled) skipWhile();
    } else if (e.key === "F11" && !e.shiftKey) {
      e.preventDefault();
      if (sessionId && !$("btnStepInto").disabled) stepInto();
    } else if (e.key === "F11" && e.shiftKey) {
      e.preventDefault();
      if (sessionId && !$("btnStepOut").disabled) stepOut();
    }
  });
}

bootstrap();

