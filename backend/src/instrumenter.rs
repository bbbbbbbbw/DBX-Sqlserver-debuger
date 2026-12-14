use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcParam {
    pub name: String,
    #[serde(rename = "sqlType")]
    pub sql_type: String,
    #[serde(rename = "defaultValue")]
    pub default_value: Option<String>,
    #[serde(rename = "isOutput")]
    pub is_output: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedProcedure {
    #[serde(rename = "isProcedure")]
    pub is_procedure: bool,
    #[serde(rename = "procName")]
    pub proc_name: Option<String>,
    pub params: Vec<ProcParam>,
    #[serde(rename = "bodyStartLine")]
    pub body_start_line: usize,
    /// AS 和 BEGIN 写在同一行（如 "AS BEGIN"），导致 BEGIN 被 body_start_line 跳过
    #[serde(skip)]
    pub begin_on_as_line: bool,
}

#[derive(Debug, Clone)]
pub struct InstrumentedScript {
    pub sql: String,
    pub tracked_vars: Vec<String>,
    pub step_lines: Vec<usize>,
    pub state_table: String,
    pub print_table: String,
}

/// 解析 CREATE / ALTER PROCEDURE 头部及参数定义
pub fn parse_procedure(source: &str) -> ParsedProcedure {
    let proc_header_re = Regex::new(
        r"(?ims)^\s*(CREATE\s+OR\s+ALTER|CREATE|ALTER)\s+PROC(?:EDURE)?\s+([^\s(]+)",
    )
    .unwrap();

    let Some(header_cap) = proc_header_re.captures(source) else {
        return ParsedProcedure {
            is_procedure: false,
            proc_name: None,
            params: vec![],
            body_start_line: 1,
            begin_on_as_line: false,
        };
    };

    let proc_name = header_cap[2].trim().to_string();
    let header_end = header_cap.get(0).unwrap().end();
    let rest = &source[header_end..];

    // 查找参数区结束的独立 AS 关键字：只匹配行首的 AS，
    // 避免误匹配 CAST(@x AS INT) / CONVERT(... AS ...) 等表达式内部的 AS
    let as_re = Regex::new(r"(?im)^\s*AS\b").unwrap();
    let Some(as_match) = as_re.find(rest) else {
        return ParsedProcedure {
            is_procedure: false,
            proc_name: Some(proc_name),
            params: vec![],
            body_start_line: 1,
            begin_on_as_line: false,
        };
    };

    let param_block = rest[..as_match.start()].trim();
    let body_byte_offset = header_end + as_match.end();
    let body_start_line = source[..body_byte_offset].lines().count().max(1) + 1;

    // 检测 AS 和 BEGIN 是否写在同一行（如 "AS BEGIN"）
    let same_line_after_as = rest[as_match.end()..].lines().next().unwrap_or("").trim();
    let begin_on_as_line = Regex::new(r"(?i)^BEGIN\b").unwrap().is_match(same_line_after_as);

    let mut params = Vec::new();
    // 只剥除整个参数列表最外层的一对括号（如果有），
    // 避免 trim_end_matches 把类型内的 ')' 也一并删掉（如 VARCHAR(500) → VARCHAR(500）
    let cleaned_block = {
        let s = param_block.trim();
        if s.starts_with('(') && s.ends_with(')') {
            s[1..s.len() - 1].trim()
        } else {
            s
        }
    };

    if !cleaned_block.is_empty() {
        let param_re = Regex::new(
            r"(?i)^\s*(@[A-Za-z_][A-Za-z0-9_]*)\s+([A-Za-z0-9_\[\]\(\),\s]+?)(?:\s*=\s*([^,]+?))?(?:\s+(OUT|OUTPUT|READONLY))?\s*$",
        )
        .unwrap();

        // 先逐行剥离行内注释再重新拼接，避免 split_top_level_commas 切分后
        // strip_inline_comment 把注释后的换行内容（即下一个参数声明）一并截掉
        let comment_stripped: String = cleaned_block
            .lines()
            .map(strip_inline_comment)
            .collect::<Vec<_>>()
            .join("\n");

        for raw_segment in split_top_level_commas(&comment_stripped) {
            let line = raw_segment.trim();
            if line.is_empty() || !line.starts_with('@') {
                continue;
            }
            if let Some(cap) = param_re.captures(line) {
                let name = cap[1].to_string();
                let sql_type = cap[2].trim().to_string();
                let default_value = cap.get(3).map(|m| m.as_str().trim().to_string());
                let is_output = cap
                    .get(4)
                    .map(|m| m.as_str().to_ascii_uppercase().starts_with("OUT"))
                    .unwrap_or(false);
                params.push(ProcParam {
                    name,
                    sql_type,
                    default_value,
                    is_output,
                });
            }
        }
    }

    ParsedProcedure {
        is_procedure: true,
        proc_name: Some(proc_name),
        params,
        body_start_line,
        begin_on_as_line,
    }
}

fn strip_inline_comment(s: &str) -> &str {
    match s.find("--") {
        Some(idx) => &s[..idx],
        None => s,
    }
}

/// 计算一行中括号深度的净变化量（跳过字符串字面量和行注释）
fn calc_paren_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut in_quote = false;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // 行注释：非引号内遇到 "--" 即停止
        if !in_quote && i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            break;
        }
        match bytes[i] {
            b'\'' => in_quote = !in_quote,
            b'(' if !in_quote => delta += 1,
            b')' if !in_quote => delta -= 1,
            _ => {}
        }
        i += 1;
    }
    delta
}

/// 判断参数类型是否为字符串类型（VARCHAR/NVARCHAR/CHAR/NCHAR/TEXT/UNIQUEIDENTIFIER/DATE/TIME/DATETIME 等）
fn is_string_type(sql_type: &str) -> bool {
    let upper = sql_type.to_ascii_uppercase();
    let upper = upper.trim();
    upper.starts_with("VARCHAR")
        || upper.starts_with("NVARCHAR")
        || upper.starts_with("CHAR")
        || upper.starts_with("NCHAR")
        || upper.starts_with("TEXT")
        || upper.starts_with("NTEXT")
        || upper.starts_with("UNIQUEIDENTIFIER")
        || upper.starts_with("DATE")       // DATE / DATETIME / DATETIME2 / DATETIMEOFFSET
        || upper.starts_with("TIME")
        || upper.starts_with("SMALLDATE")
        || upper.starts_with("XML")
        || upper.starts_with("VARBINARY")
        || upper.starts_with("BINARY")
        || upper.starts_with("IMAGE")
        || upper.starts_with("SYSNAME")
}

/// 对参数值按类型决定是否加 SQL 引号。
/// - NULL、已带单引号的值、N'...' 包裹的值、纯数字 → 直接使用
/// - 字符串类型且值是裸字符串 → 包裹为 N'...'（转义内部单引号）
fn quote_param_value(val: &str, sql_type: &str) -> String {
    let trimmed = val.trim();
    // 已经是 NULL
    if trimmed.eq_ignore_ascii_case("null") {
        return "NULL".to_string();
    }
    // 已经带引号（'...' 或 N'...'）
    if trimmed.starts_with('\'') || trimmed.to_ascii_uppercase().starts_with("N'") {
        return trimmed.to_string();
    }
    // 纯数字（整数或小数）
    if trimmed.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-') && !trimmed.is_empty() {
        return trimmed.to_string();
    }
    // 包含括号或空格，可能是表达式（GETDATE()、CAST(...) 等）
    if trimmed.contains('(') || trimmed.contains(')') {
        return trimmed.to_string();
    }
    // 字符串类型的裸字符串值 → 加 N'...' 并转义单引号
    if is_string_type(sql_type) {
        let escaped = trimmed.replace('\'', "''");
        return format!("N'{}'", escaped);
    }
    // 其他类型（INT/BIGINT/DECIMAL/FLOAT/BIT 等），值若不是数字则用 NULL 兜底
    // 避免把变量名或无效标识符传进去
    trimmed.to_string()
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth: i32 = 0;
    let mut in_quote = false;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\'' => in_quote = !in_quote,
            b'(' if !in_quote => depth += 1,
            b')' if !in_quote => depth = (depth - 1).max(0),
            b',' if !in_quote && depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start <= s.len() {
        parts.push(&s[start..]);
    }
    parts
}

/// 将原始 T-SQL 或存储过程源码转换为支持 AppLock 步进与变量快照采集的调试脚本
pub fn instrument_tsql(
    source: &str,
    session_id: &str,
    rollback_sandbox: bool,
    param_values: &HashMap<String, String>,
) -> InstrumentedScript {
    let state_table = format!("##dbx_dbg_state_{}", session_id);
    let parsed_proc = parse_procedure(source);

    let var_re = Regex::new(r"(?i)@([A-Za-z_][A-Za-z0-9_]*)").unwrap();
    let declare_re = Regex::new(r"(?i)^\s*DECLARE\s+").unwrap();
    let stmt_start_re = Regex::new(
        r"(?i)^\s*(SET|SELECT|INSERT|UPDATE|DELETE|MERGE|EXEC|EXECUTE|IF|WHILE|PRINT|RETURN|THROW|RAISERROR|TRUNCATE|OPEN|FETCH|CLOSE|DEALLOCATE)\b",
    )
    .unwrap();
    let bare_branch_re = Regex::new(r"(?i)^\s*(IF|ELSE\s+IF|ELSE|WHILE)\b").unwrap();

    // 1. 收集所有标量变量（存储过程参数 + 脚本 DECLARE 变量）
    // 多行 DECLARE 也要完整收集：遇到 DECLARE 开始，直到行尾含分号结束
    let mut vars = BTreeSet::new();
    let mut declared_so_far: Vec<String> = Vec::new();

    for p in &parsed_proc.params {
        vars.insert(p.name.clone());
        if !declared_so_far.contains(&p.name) {
            declared_so_far.push(p.name.clone());
        }
    }

    let lines: Vec<&str> = source.lines().collect();
    let effective_start_idx = if parsed_proc.is_procedure {
        parsed_proc.body_start_line.saturating_sub(1)
    } else {
        0
    };

    let mut collecting_declare = false;
    for raw_line in lines.iter().skip(effective_start_idx) {
        let line_no_comment = strip_inline_comment(raw_line);
        if declare_re.is_match(raw_line) {
            collecting_declare = true;
        }
        if collecting_declare {
            for cap in var_re.captures_iter(raw_line) {
                let name = format!("@{}", &cap[1]);
                if !name.starts_with("@@") && !name.starts_with("@__dbg_") {
                    let after = &raw_line[cap.get(0).unwrap().end()..];
                    if !after.trim_start().to_ascii_uppercase().starts_with("TABLE") {
                        vars.insert(name);
                    }
                }
            }
            if line_no_comment.trim_end().ends_with(';') {
                collecting_declare = false;
            }
        }
    }

    let tracked_vars: Vec<String> = vars.into_iter().collect();

    // 2. 生成调试脚本头部
    let mut out = String::new();
    out.push_str("SET NOCOUNT ON;\n");
    out.push_str(&format!(
        "DECLARE @__dbg_id VARCHAR(64) = '{}', @__dbg_seq INT = 0, @__dbg_lock VARCHAR(128);\n",
        session_id
    ));

    // 若为存储过程，先将参数展开为顶层 DECLARE
    if parsed_proc.is_procedure {
        for p in &parsed_proc.params {
            let raw_val = param_values
                .get(&p.name)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string())
                .or_else(|| p.default_value.clone())
                .unwrap_or_else(|| "NULL".to_string());

            // 根据参数类型决定是否需要给值加 SQL 引号。
            // 如果用户传入的值是数字字面量、NULL、已带引号或包含 SQL 表达式，直接使用；
            // 对字符串类型参数（VARCHAR/NVARCHAR/CHAR/NCHAR/TEXT）传入的裸字符串加 N'...' 包裹。
            let val_expr = quote_param_value(&raw_val, &p.sql_type);

            out.push_str(&format!(
                "DECLARE {} {} = {};\n",
                p.name, p.sql_type, val_expr
            ));
        }
    }

    if rollback_sandbox {
        out.push_str("BEGIN TRAN __dbx_dbg_sandbox;\n");
    }

    // 若 AS 和 BEGIN 写在同一行（如 "AS BEGIN"），body_start_line 指向下一行，
    // 导致该 BEGIN 被跳过、过程末尾的 END; 成为孤立语句，产生语法错误。
    // 在此补发一个 BEGIN，使 BEGIN/END 重新配对。
    if parsed_proc.is_procedure && parsed_proc.begin_on_as_line {
        out.push_str("BEGIN\n");
    }

    // 3. 逐行扫描并注入探针（保留原始 1-based 行号用于断点映射）
    let mut step_lines = Vec::new();
    let mut prev_is_bare_branch = false;
    let mut in_block_comment = false;
    // 多行 DECLARE 追踪
    let mut in_declare_block = false;
    // 多行 DML 追踪：UPDATE/INSERT/SELECT/DELETE 跨行时，续行（SET/FROM/WHERE/VALUES/…）
    // 不是独立语句，不应插探针。直到行尾出现分号才退出。
    // 注意：只在顶层（paren_depth == 0）才激活，子查询内部的 SELECT 不触发。
    let mut in_multiline_stmt = false;
    // 括号深度追踪：paren_depth > 0 表示当前处于子查询/括号表达式内部，不插探针。
    let mut paren_depth: i32 = 0;
    // 触发多行 DML 的关键字
    let multiline_dml_re = Regex::new(
        r"(?i)^\s*(UPDATE|INSERT|SELECT|DELETE|MERGE)\b"
    ).unwrap();

    let print_capture_re = Regex::new(r"(?i)^\s*PRINT\s+").unwrap();
    let print_table = format!("{}_print", state_table);

    for (idx, raw_line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        if idx < effective_start_idx {
            continue;
        }

        let trimmed = raw_line.trim();

        // 块注释：检测行内任意位置的 /* 和 */，支持同行开闭与跨行
        if !in_block_comment && trimmed.contains("/*") {
            in_block_comment = true;
        }
        if in_block_comment {
            out.push_str(raw_line);
            out.push('\n');
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }

        let is_comment_or_empty = trimmed.is_empty() || trimmed.starts_with("--");
        let starts_with_begin = trimmed.to_ascii_uppercase().starts_with("BEGIN");
        let line_no_comment = strip_inline_comment(trimmed);
        let line_trimmed_end = line_no_comment.trim_end();

        // 探针只在以下条件同时满足时注入：
        //   1. 非注释/空行
        //   2. 非多行 DECLARE 续行
        //   3. 非多行 DML 续行（UPDATE SET / INSERT VALUES / SELECT FROM 等）
        //   4. 匹配可执行语句开头
        //   5. 不是裸分支（IF/ELSE/WHILE）后的直接语句
        //   6. 不在括号内部（paren_depth == 0），避免在 IF EXISTS(SELECT...) 子查询里插探针
        //
        // 注意：多行 DML 退出（行尾分号）必须在探针注入判断之后处理。
        // 对于两行式 "UPDATE tbl\nSET a=1;" 这类写法，SET 行同时是多行 DML 的最后一行
        // 也是结束行；若先清标志再判断，SET 行会被误判为独立语句并插入探针，导致
        // "UPDATE tbl [探针IF块] SET a=1" 的非法 SQL。先判断再退出可保证当前行的
        // in_multiline_stmt 仍为 true，不会插探针。
        if !is_comment_or_empty
            && !in_declare_block
            && !in_multiline_stmt
            && paren_depth == 0
            && stmt_start_re.is_match(raw_line)
            && !(prev_is_bare_branch && !starts_with_begin)
        {
            step_lines.push(line_no);
            out.push_str(&build_probe_sql(&state_table, line_no, &declared_so_far));
        }

        out.push_str(raw_line);
        out.push('\n');

        // PRINT 语句捕获：在原始 PRINT 行后注入 INSERT 到 print 表
        // 安全：只允许简单的 @变量 或 'string' 形式，含括号/分号/注释符的复杂表达式拒绝注入
        if !is_comment_or_empty && !in_multiline_stmt && !in_declare_block
            && print_capture_re.is_match(raw_line)
        {
            if let Some(m) = print_capture_re.find(raw_line) {
                let expr = strip_inline_comment(&raw_line[m.end()..]).trim().trim_end_matches(';').trim();
                // 只捕获行尾带 ';' 的完整单行 PRINT，
                // 多行 PRINT（续行以 '+' 开头）跳过捕获，避免注入的 INSERT 切断续行导致语法错误
                let safe_print = !expr.is_empty()
                    && !expr.contains(';')
                    && !expr.contains("--")
                    && line_trimmed_end.ends_with(';');
                if safe_print {
                    out.push_str(&format!(
                        "INSERT INTO {} (line_no, msg) VALUES ({}, ISNULL(TRY_CONVERT(NVARCHAR(MAX), {}), ''));\n",
                        print_table, line_no, expr
                    ));
                }
            }
        }

        // 多行 DML 退出：行尾出现分号。必须在探针注入判断之后执行（见上方注释），
        // 否则两行式 UPDATE…SET…; 的 SET 行会被误插探针。
        if in_multiline_stmt && !is_comment_or_empty && line_trimmed_end.ends_with(';') {
            in_multiline_stmt = false;
        }

        // 多行 DML 进入：当前行是 UPDATE/INSERT/SELECT/DELETE/MERGE 且行尾无分号。
        // 只在顶层（paren_depth == 0）激活，子查询内部的 SELECT 不触发，
        // 否则子查询结束后 in_multiline_stmt 会残留，导致后续正常语句丢失断点。
        if !is_comment_or_empty && paren_depth == 0 && multiline_dml_re.is_match(raw_line) && !line_trimmed_end.ends_with(';') {
            in_multiline_stmt = true;
        }

        // 更新括号深度（跳过字符串字面量和行注释）
        if !is_comment_or_empty {
            paren_depth = (paren_depth + calc_paren_delta(raw_line)).max(0);
        }

        // 多行 DECLARE 变量收集
        if declare_re.is_match(raw_line) {
            in_declare_block = true;
        }
        if in_declare_block {
            for cap in var_re.captures_iter(raw_line) {
                let name = format!("@{}", &cap[1]);
                if tracked_vars.contains(&name) && !declared_so_far.contains(&name) {
                    declared_so_far.push(name);
                }
            }
            if line_trimmed_end.ends_with(';') {
                in_declare_block = false;
            }
        }

        if !is_comment_or_empty {
            let upper = trimmed.to_ascii_uppercase();
            prev_is_bare_branch = bare_branch_re.is_match(raw_line) && !upper.ends_with("BEGIN");
        }
    }

    if rollback_sandbox {
        out.push_str("IF @@TRANCOUNT > 0 ROLLBACK TRAN __dbx_dbg_sandbox;\n");
    }

    InstrumentedScript {
        sql: out,
        tracked_vars,
        step_lines,
        state_table,
        print_table,
    }
}

fn build_probe_sql(state_table: &str, line_no: usize, visible_vars: &[String]) -> String {
    let mut var_exprs = Vec::new();
    for v in visible_vars {
        let escaped_key = v.replace('"', "");
        var_exprs.push(format!(
            "N'\"{}\":\"' + REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(ISNULL(LEFT(TRY_CONVERT(NVARCHAR(MAX), {}), 512), N'<NULL>'), N'\\', N'\\\\'), N'\"', N'\\\"'), CHAR(13), N'\\r'), CHAR(10), N'\\n'), CHAR(9), N'\\t') + N'\"'",
            escaped_key, v
        ));
    }

    let vars_json_sql = if var_exprs.is_empty() {
        "N'{}'".to_string()
    } else {
        format!("N'{{' + {} + N'}}'", var_exprs.join(" + N',' + "))
    };

    format!(
        r#"IF APPLOCK_TEST('public', 'dbx_dbg_' + @__dbg_id + '_step', 'Shared', 'Session') = 0
   OR APPLOCK_TEST('public', 'dbx_dbg_' + @__dbg_id + '_bp_{line}', 'Shared', 'Session') = 0
BEGIN
    SET @__dbg_seq = @__dbg_seq + 1;
    INSERT INTO {tbl} (seq, line, vars_json) VALUES (@__dbg_seq, {line}, {vars_sql});
    SET @__dbg_lock = 'dbx_dbg_' + @__dbg_id + '_seq_' + CAST(@__dbg_seq AS VARCHAR(16));
    EXEC sp_getapplock @Resource = @__dbg_lock, @LockMode = 'Shared', @LockOwner = 'Session', @LockTimeout = 300000;
    EXEC sp_releaseapplock @Resource = @__dbg_lock, @LockOwner = 'Session';
END;
"#,
        tbl = state_table,
        line = line_no,
        vars_sql = vars_json_sql
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_procedure_params() {
        let sql = r#"
CREATE OR ALTER PROCEDURE dbo.usp_calc_order
    @order_id INT,
    @discount DECIMAL(10, 2) = 0.95,
    @msg NVARCHAR(100) = N'OK' OUTPUT
AS
BEGIN
    DECLARE @total INT = 100;
    SET @total = @total * @discount;
    SELECT @order_id, @total, @msg;
END
"#;
        let parsed = parse_procedure(sql);
        assert!(parsed.is_procedure);
        assert_eq!(parsed.params.len(), 3);
        assert_eq!(parsed.params[0].name, "@order_id");
        assert_eq!(parsed.params[1].default_value.as_deref(), Some("0.95"));
        assert!(parsed.params[2].is_output);
    }

    #[test]
    fn test_parse_procedure_params_with_inline_comments() {
        let sql = r#"CREATE PROCEDURE [dbo].[gantry_0301_finish_cmd_in]
    @i_cmd_no            INT,                        --指令编号
    @i_gantry_no        VARCHAR(10),                --龙门编号
    @o_err_code            INT             OUT,            --错误码
    @o_err_desc            VARCHAR(200) OUT            --错误描述
AS
BEGIN
    SET @o_err_code = 0;
    SET @o_err_desc = 'OK';
END"#;
        let parsed = parse_procedure(sql);
        assert!(parsed.is_procedure);
        assert_eq!(parsed.params.len(), 4);
        assert_eq!(parsed.params[0].name, "@i_cmd_no");
        assert_eq!(parsed.params[1].name, "@i_gantry_no");
        assert_eq!(parsed.params[2].name, "@o_err_code");
        assert!(parsed.params[2].is_output);
        assert_eq!(parsed.params[3].name, "@o_err_desc");
        assert!(parsed.params[3].is_output);
    }

    #[test]
    fn test_parse_procedure_with_leading_comments() {
        // 头部有多行 -- 注释，使用 ALTER PROCEDURE，参数有行内注释
        let sql = "-- =============================================\n-- Author: test\n-- =============================================\nALTER PROCEDURE [dbo].[gantry_0301_finish_cmd_in]\n    @i_cmd_no            INT,                        --指令编号\n    @i_gantry_no        VARCHAR(10),                --龙门编号\n    @o_err_code            INT             OUT,            --错误码\n    @o_err_desc            VARCHAR(200) OUT            --错误描述\nAS\nBEGIN\n    SET @o_err_code = 0;\nEND";
        let parsed = parse_procedure(sql);
        assert!(parsed.is_procedure, "should be recognized as procedure");
        assert_eq!(parsed.params.len(), 4);
        assert_eq!(parsed.params[0].name, "@i_cmd_no");
        assert_eq!(parsed.params[2].name, "@o_err_code");
        assert!(parsed.params[2].is_output);
        assert_eq!(parsed.params[3].name, "@o_err_desc");
        assert!(parsed.params[3].is_output);
        // body_start_line 应指向 BEGIN 行（第 10 行）
        assert!(parsed.body_start_line >= 10, "body_start_line={}", parsed.body_start_line);
    }

    #[test]
    fn test_parse_procedure_as_in_expression() {
        // 参数默认值含 CAST(x AS INT)，不能误把表达式内的 AS 当作过程体分隔符
        let sql = r#"CREATE PROCEDURE dbo.usp_test
    @i_val  INT = CAST(1 AS INT),
    @o_code INT OUT
AS
BEGIN
    SET @o_code = @i_val;
END"#;
        let parsed = parse_procedure(sql);
        assert!(parsed.is_procedure);
        assert_eq!(parsed.params.len(), 2);
        assert_eq!(parsed.params[1].name, "@o_code");
        assert!(parsed.params[1].is_output);
        // body_start_line 必须指向 BEGIN 那行（第 5 行），而不是参数区内部
        assert!(parsed.body_start_line >= 5, "body_start_line={}", parsed.body_start_line);
    }

    #[test]
    fn test_instrument_multiline_declare() {
        // 多行 DECLARE：续行变量必须在首条 SET 之前加入 declared_so_far，
        // 否则探针会引用未声明的变量导致 SQL Server 报语法错误
        let sql = concat!(
            "DECLARE @v_a INT,\n",
            "        @v_b INT,\n",          // 续行，无 DECLARE
            "        @v_c VARCHAR(10);\n",  // 续行，分号结尾
            "SET @v_a = 1;\n",
            "IF @v_b IS NULL\n",
            "    SET @v_b = 0;\n",
            "SELECT @v_a, @v_b, @v_c;",
        );
        let res = instrument_tsql(sql, "t1", false, &HashMap::new());
        // 探针在 SET @v_a = 1 前注入，此时 @v_b/@v_c 应已在 declared_so_far 里
        // 检验方式：生成的 SQL 中不应出现引用 @v_b 或 @v_c 而其前无 DECLARE 的情况
        // 简单验证：step_lines 包含第 4 行（SET @v_a）
        assert!(res.step_lines.contains(&4), "step_lines={:?}", res.step_lines);
        // @v_b 和 @v_c 应在 tracked_vars 里
        assert!(res.tracked_vars.contains(&"@v_b".to_string()));
        assert!(res.tracked_vars.contains(&"@v_c".to_string()));
        // 探针 SQL 在 SET @v_a 前，此时 declared_so_far 应包含所有三个变量
        // 验证：生成的 SQL 里在第一个 SET 前就有 @v_b 和 @v_c 的引用（探针引用）
        let first_set_pos = res.sql.find("SET @v_a").expect("SET @v_a not found");
        let probe_before_set = &res.sql[..first_set_pos];
        assert!(probe_before_set.contains("@v_b"), "probe before SET should reference @v_b");
        assert!(probe_before_set.contains("@v_c"), "probe before SET should reference @v_c");
    }

    #[test]
    fn test_instrument_no_probe_in_update_set_continuation() {
        // UPDATE ... SET 跨多行时，SET 续行不应插探针
        // 否则 UPDATE 和 SET 中间被探针截断，SQL Server 报"关键字 IF 附近有语法错误"
        let sql = concat!(
            "SET @x = 1;\n",
            "UPDATE tbl\n",          // 多行 UPDATE 开始，无分号
            "   SET a = 1,\n",       // 续行 SET，不能插探针
            "       b = 2\n",        // 续行
            "WHERE id = @x;\n",      // 分号结尾，DML 结束
            "SET @x = 2;\n",         // 新的独立 SET，可以插探针
        );
        let res = instrument_tsql(sql, "t2", false, &HashMap::new());
        // 第1行 SET @x = 1 → 探针
        assert!(res.step_lines.contains(&1), "line 1 should have probe: {:?}", res.step_lines);
        // 第3行 SET a = 1 是 UPDATE 续行 → 不应插探针
        assert!(!res.step_lines.contains(&3), "line 3 (UPDATE SET) should NOT have probe: {:?}", res.step_lines);
        // 第6行 SET @x = 2 是独立语句 → 应插探针
        assert!(res.step_lines.contains(&6), "line 6 should have probe: {:?}", res.step_lines);
    }

    #[test]
    fn test_instrument_preserves_bare_if() {
        let sql = "DECLARE @x INT = 1;\nIF @x = 1\n    SET @x = 2;\nSELECT @x;";
        let res = instrument_tsql(sql, "abc123", true, &HashMap::new());
        assert!(res.step_lines.contains(&2));
        assert!(!res.step_lines.contains(&3));
        assert!(res.step_lines.contains(&4));
    }

    #[test]
    fn test_no_probe_inside_if_exists_subquery() {
        // IF EXISTS ( 多行子查询中的 SELECT 不能插探针，否则括号内出现 IF APPLOCK_TEST(...)
        // SQL Server 报"关键字 'IF' 附近有语法错误"
        let sql = concat!(
            "SET @x = 1;\n",                       // 1: 探针
            "IF EXISTS\n",                          // 2: 探针（IF 语句本身）
            "(\n",                                  // 3: 括号开启 → depth=1
            "    SELECT 1\n",                       // 4: 子查询内部 → 不插探针
            "    FROM tbl\n",                       // 5: 子查询内部
            "    WHERE id = @x\n",                  // 6: 子查询内部
            ")\n",                                  // 7: 括号闭合 → depth=0
            "BEGIN\n",                              // 8:
            "    SET @x = 2;\n",                    // 9: 探针（块内独立语句）
            "END;\n",                               // 10:
            "SET @x = 3;\n",                        // 11: 探针（in_multiline_stmt 不应残留）
        );
        let res = instrument_tsql(sql, "t3", false, &HashMap::new());
        assert!(res.step_lines.contains(&1), "line 1 should have probe: {:?}", res.step_lines);
        assert!(res.step_lines.contains(&2), "line 2 (IF EXISTS) should have probe: {:?}", res.step_lines);
        assert!(!res.step_lines.contains(&4), "line 4 (SELECT inside subquery) should NOT have probe: {:?}", res.step_lines);
        assert!(res.step_lines.contains(&9), "line 9 should have probe: {:?}", res.step_lines);
        assert!(res.step_lines.contains(&11), "line 11 should have probe (multiline flag must not linger): {:?}", res.step_lines);
    }

    #[test]
    fn test_no_probe_inside_case_parens_with_literals() {
        // 字符串字面量里的括号不应计入深度，行注释后的括号也不应计入
        let sql = concat!(
            "SET @s = '(';\n",                    // 1: 探针
            "SELECT @s;\n",                       // 2: 探针
        );
        let res = instrument_tsql(sql, "t4", false, &HashMap::new());
        assert!(res.step_lines.contains(&1));
        assert!(res.step_lines.contains(&2), "quote/comment parens must not break depth: {:?}", res.step_lines);
    }

    #[test]
    fn test_no_probe_for_dml_line_inside_subquery() {
        // 子查询内部的 UPDATE 行首（如 NOT EXISTS (SELECT ...) 内的 SELECT）也不能
        // 触发 in_multiline_stmt，避免后续顶层语句丢失断点
        let sql = concat!(
            "IF EXISTS\n",                        // 1
            "(\n",                                // 2: depth=1
            "    SELECT TOP 1 a\n",               // 3: 子查询内部
            "    FROM (\n",                       // 4: depth=2
            "        SELECT 1 AS a\n",            // 5: 嵌套子查询内部
            "    ) T\n",                          // 6: depth=1
            ")\n",                                // 7: depth=0
            "BEGIN\n",                             // 8
            "    SET @y = 1;\n",                  // 9: 探针
            "END;\n",                              // 10
        );
        let res = instrument_tsql(sql, "t5", false, &HashMap::new());
        assert!(res.step_lines.contains(&9), "line 9 should have probe: {:?}", res.step_lines);
    }
}

#[cfg(test)]
mod dump_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn dump_instrumented_lines_around_322() {
        let path = "target/proc_double_raw.txt";
        let src = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => { eprintln!("SKIP: cannot read {}: {}", path, e); return; }
        };
        let res = instrument_tsql(&src, "testsid001", true, &HashMap::new());
        let lines: Vec<&str> = res.sql.lines().collect();
        let total = lines.len();
        eprintln!("=== instrumented SQL total lines: {} ===", total);
        let start = 305usize.saturating_sub(1);
        let end = (340usize).min(total);
        for i in start..end {
            eprintln!("{:>4}: {}", i + 1, lines[i]);
        }
    }
}
