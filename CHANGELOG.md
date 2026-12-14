# Changelog

## [0.3.0 修订] - 2026-12-12

### Bug 修复
- 跳过循环（skipTo）死锁：批次开头的 `DELETE FROM ##状态表` 会等待被调试会话沙箱事务中未提交的行锁，而被调试会话又在等 ctrl 持有的 seq 锁，导致整批失败、锁状态错乱。已移除 DELETE 与 `last_seen_seq = 0` 重置；批次失败时不再推进内部状态，改发 `debugger/commandFailed` 事件（会话保持暂停，可重试）
- 快捷键 `Shift+F10` 被 `F10` 分支先匹配，实际执行的是单步而非跳过循环
- 跳过循环按钮在循环体含 `IF … BEGIN … END` 时被禁用：WHILE 范围识别改为基于 token 的 BEGIN/END 配对，正确处理同行 `WHILE … BEGIN`、`BEGIN TRAN`、`CASE … END`、`BEGIN TRY/CATCH`、注释与字符串中的关键字、无 BEGIN 的单语句循环体、嵌套循环（取最内层）

---

## [0.3.0] - 2026-12-11

### 新功能
- **跳出子过程（Step Out Shift+F11）**：在子过程内调试时，一键跳出当前子过程返回父过程调用点。跳出前会自动禁用子过程内所有断点，保证 continue 一路跑完整个子过程，finished 事件触发后自动恢复父帧并单步放行
- **跳过循环原子化（Shift+F10）**：新增后端原子命令 `debugger/skipTo`。后端在会话内自行跟踪所有活跃断点锁，跳过循环时在同一个 SQL 批次内释放全部 `_bp_` 锁与 `_step` 锁、仅在目标行加锁，从根上消除前端多次 toggleBreakpoint + continue 之间的锁状态不同步问题。轮询到目标行暂停后，后端自动恢复原用户断点锁。按钮仅在当前暂停行位于 WHILE 循环内时启用

### Bug 修复
- 跳过循环（Shift+F10）按钮的 onclick 绑定缺失（之前点按钮无任何响应）
- 跳过循环时无论循环体内是否有断点都逐步暂停：根因是 Continue 命令释放 `_step` 锁后探针仍逐条命中循环内断点锁；改为后端 skipTo 原子释放后修复
- 跳出子过程时如果子过程内有断点，continue 会停在断点而不是跑完整个子过程
- btnSkipWhile 在非 WHILE 循环内时仍为可点状态

---

## [0.2.0] - 2026-12-11

### 新功能
- **T-SQL 语法高亮**：关键字、字符串、注释、`@变量`、`@@系统变量`、数字分色显示，颜色随 DBX 主题切换
- **PRINT 输出捕获**：存储过程调试时 `PRINT` 语句的输出实时显示在日志面板（琥珀色）
- **进入子过程（Step Into F11）**：暂停在 `EXEC` 行时可进入子过程内部调试，支持调用栈面包屑导航和自动返回父层
- **跳过 WHILE 循环（Shift+F10）**：在循环体内按快捷键直接跳到循环结束后第一行（通过临时断点+Continue实现）
- **自动建立调试连接**：右键进入存储过程时，自动用源连接信息在 Sidecar 中建立调试连接

### Bug 修复
- 修复多行 `DECLARE` 续行变量不被收集导致探针引用未声明变量（SQL error 137）
- 修复 `UPDATE ... SET` 跨行写法中 `SET` 续行被误识别为独立语句插入探针（SQL error 156）
- 修复头部有 `--` 注释行的 `ALTER PROCEDURE` 无法识别（`proc_header_re` 缺少 `m` 标志）
- 修复参数后带行内注释 `--` 时参数解析失败（`@o_err_code` 被当作入参显示）
- 修复 `CAST(@x AS INT)` 中的 `AS` 被误识别为过程体分隔符（error 111）
- 修复 `PRINT @var;` 末尾分号被带入 INSERT 导致 SQL 语法错误（error 102）
- 修复子过程参数传递：通过解析 `EXEC` 行的 `@形参=@实参` 映射正确传入父过程变量值
- 修复字符串类型参数裸值未加引号（`F12` 被当列名，error 207）
- 修复 UI 重复代码导致 `renderCodeView` 被旧版覆盖、代码区不显示 SQL

### 安全修复
- `fetchProcedure` 过程名白名单验证，防止 SQL 注入
- `USE [database]` 数据库名白名单验证
- PRINT 表达式注入过滤（拒绝含 `;` 或 `--` 的复杂表达式）
- OUTPUT 参数不再显示为可编辑入参，切换存储过程时清理残留 OUTPUT 参数值

### UI 改进
- 浅色主题适配：按钮、文字、输入框、语法高亮全部支持 `prefers-color-scheme: light`
- 当前暂停行自动滚动居中（`scrollIntoView center` + `requestAnimationFrame`）
- OUTPUT 参数在入参面板显示"无入参（所有参数均为 OUTPUT）"提示

---

## [0.1.0] - 2026-12-11

### 初始版本
- JSON-RPC 2.0 / stdio-jsonl Sidecar 通信协议
- SQL Server TDS 连接管理（连接/断开/测试/列表）
- T-SQL 插桩调试引擎：AppLock 步进机制
- 存储过程解析（参数提取、body_start_line 定位）
- 单步跳过（F10）、继续（F5）、停止（Shift+F5）、断点切换
- 变量快照采集（所有标量变量序列化为 JSON）
- 事务沙箱（调试结束自动 ROLLBACK）
- 存储过程参数面板（入参填值）
- 右键从 DBX 存储过程节点进入调试
