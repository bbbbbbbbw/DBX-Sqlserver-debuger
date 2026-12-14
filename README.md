# SQL Server T-SQL Debugger (DBX Plugin)

面向 **DBX** 的 SQL Server T-SQL 交互式调试插件（Rust Sidecar + 沙箱前端工作台）。

## 核心原理

1. **免 `sysadmin` / 免 DCOM**：不依赖已弃用的微软原生 DCOM 调试协议，基于纯 Rust TDS 驱动 (`tiberius`) 直连任意 Windows / Linux / Docker / 云 RDS SQL Server。
2. **双会话 `AppLock` 步进 + 临时状态表**：
   - **Controller 会话**：通过 `sp_getapplock` 控制单步锁（`_step`）、行断点锁（`_bp_<line>`）与步进序号锁（`_seq_<n>`），并在 `tempdb` 中维护仅属于当前调试会话的 `##dbx_dbg_state_<id>` 状态表（断开连接自动销毁，不污染业务库）。
   - **Debuggee 会话**：执行经插桩引擎改写的 T-SQL，命中断点或单步锁时将当前作用域内所有 `@局部变量` 序列化写入状态表并等待放行。
3. **默认事务回滚沙箱**：默认包裹 `BEGIN TRAN __dbx_dbg_sandbox ... ROLLBACK TRAN`，调试 `INSERT / UPDATE / DELETE` 存储过程时不会修改真实业务数据。
4. **存储过程自动解析与右键联动**：支持从 DBX 对象树右键存储过程打开工作台（基于 `host.data:read` 自动拉取 `OBJECT_DEFINITION`），并自动提取 `CREATE [OR ALTER] PROCEDURE` 参数生成可视化入参表单。

---

## 目录结构

```text
dbx-plugin-mssql-tsql-debugger/
├── manifest.json          # DBX Manifest v1 插件契约
├── dbx-plugin.toml        # dbx-plugin CLI 打包配置
├── assets/debugger.svg    # 插件图标
├── scripts/build.ps1      # Windows 一键编译与打包脚本
├── ui/                    # 前端调试工作台（无构建依赖，纯静态资源）
│   ├── index.html
│   ├── styles.css
│   └── app.js
└── backend/               # Rust 原生 Sidecar（独立 JSON-RPC 2.0 stdio-jsonl 实现）
    ├── Cargo.toml
    └── src/
        ├── main.rs        # 并发 JSON-RPC 2.0 路由
        ├── engine.rs      # 双会话 AppLock 调试协调器
        └── instrumenter.rs# T-SQL 插桩器 & 存储过程参数解析器
```

---

## 编译、联调与安装步骤（Windows）

### 1. 环境准备
- 安装 Rust 工具链（`cargo` / `rustc`）
- 安装 DBX 插件 CLI：
  ```powershell
  npm install --global @dbx-app/plugin-cli
  ```

### 2. 编译 Rust Sidecar 并打包 `.dbxp`
在项目根目录执行：
```powershell
.\scripts\build.ps1
```
或手动分步执行：
```powershell
cd backend
cargo test
cargo build --release
cd ..
mkdir bin\windows-x64 -Force
copy backend\target\release\backend.exe bin\windows-x64\backend.exe
dbx-plugin package .
```

> **macOS / Linux 开发者**：将 `manifest.json` 中的 `entrypoints.backend.executable` 修改为对应平台路径（如 `bin/darwin-arm64/backend` 或 `bin/linux-x64/backend`），并复制对应编译产物即可。

### 3. 本地开发宿主调试
```powershell
dbx-plugin dev --path . --port 5190
```
打开终端输出的 `http://127.0.0.1:5190/` 即可验证界面、连接测试与诊断日志。

### 4. 安装到 DBX 桌面端
1. 打开 DBX -> **插件中心 → 设置**，开启 **允许安装未签名开发包**。
2. 选择 `dist/` 目录下生成的 `.dbxp` 文件完成安装。
3. 在 DBX 中新建一个 **SQL Server 调试连接**，连接后即可进入 T-SQL 调试工作台。
4. 快捷键：`F5` 开始/继续、`F10` 单步跳过、`Shift+F5` 停止并回滚。
