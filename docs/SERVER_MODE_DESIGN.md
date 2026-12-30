# 拾光（ShiGuang）服务端模式设计文档

> 版本：v2.0 · 定位：个人自部署私有云 + 本地桌面端协同（Local-First + Server Enhanced）

## 1. 模式定位

拾光支持两种运行模式（配置项 `app_mode`，仅本机保存、永不同步）：

1. **本地模式（`local`）**：100% 保持现有纯本地行为，零外部依赖。
2. **服务端模式（`server`）**：在本地能力完整保留的前提下，绑定一个个人部署的 `shiguang-server` 实例，解锁：
   - **全量配置与资产双向同步**（除聊天记录与本机路径强绑定项外全同步）；
   - **按需上下文继承的任务委托**（本地聊天不上云，仅委托时打包指定会话快照发给服务端 AI 执行）；
   - **服务端独立 AI 交互 + 内嵌 Web 端**（手机/浏览器随时对话与审批任务）；
   - **外部 CLI 跨端同步安装与凭据同步**（阿里云 `aliyun`、飞书 CLI、火山 `ve`、GitHub `gh` 等本地与服务端一致可用）；
   - **双端定时任务区分调度**（明确区分 `server` 服务端 7×24 执行 与 `local_device` 指定本机执行）。

## 2. 工程目录结构

为保持 `src-tauri/` 与 `src-tauri/sidecars/` 现有独立构建脚本和 `--locked` 约束零破坏，服务端采用独立 Cargo Workspace：

```text
deskHelper/
├── server/
│   ├── Cargo.toml                  # 服务端独立 Workspace
│   ├── shiguang-protocol/          # 共享协议 DTO（桌面端通过 path 依赖直接复用）
│   ├── shiguang-server/            # 极低内存单二进制 Rust 服务端（Axum + SQLite + AES-GCM + WS + rust-embed）
│   │   └── web-dist/               # 编译后的 Web 控制台静态资源（嵌入二进制）
│   └── web/                        # 轻量 React + Tailwind Web 控制台源码
├── src-tauri/
│   ├── plugins/cloud/              # 新增内置插件：服务端模式 UI 标签页与 AI 工具定义
│   └── src/cloud/                  # 桌面端服务端模式模块（同步、自部署、委托、CLI、定时任务）
└── src/
    └── components/CloudTab.tsx     # 主窗口「云端模式」管理页（模式、自部署、同步、CLI、定时任务、委托）
```

## 3. 低内存设计规范（`shiguang-server`）

- 单静态二进制，零外部 DB/Node/Python 进程；
- Tokio 工作线程默认 `SHIGUANG_WORKERS=2`；
- SQLite WAL + `PRAGMA cache_size=-4000`（4MB）+ `PRAGMA mmap_size=0` + `PRAGMA temp_store=FILE`；
- 静态 Web 资源经 `rust-embed` 直接嵌入；
- 外部 CLI 短生命周期子进程执行，结束即释放；
- systemd 服务默认 `MemoryHigh=128M` / `MemoryMax=256M`。

## 4. 安全与加密模型

- **鉴权**：部署时生成随机 `SHIGUANG_BOOTSTRAP_TOKEN`，设备通过 `/api/v1/auth/register` 注册换取独立 `device_token`（SHA-256 哈希存库，支持按设备单点吊销）；Web 端支持管理员口令或设备 Token 登录。
- **静态信封加密**：服务端启动加载 32 字节 `SHIGUANG_MASTER_KEY`（hex/base64），使用 **AES-256-GCM** 加密存储所有敏感数据（LLM API Key、视觉/System One Key、SSH 密码与私钥内容、外部 CLI 环境变量密钥与配置文件）。

## 5. 数据同步矩阵

### 5.1 同步域（Namespace）
- `settings`：通用设置白名单（排除 `app_mode` / `desktop_path` / `organize_root` / `autostart` / `temp_path`）+ 全部 `llm_profiles`（加密）；
- `profile_entries`：个人信息补充条目；
- `skills`：外部 Skills 目录清单（文件级 SHA-256 内容寻址 blob）+ `.meta.json` 启停表；
- `servers`：`servers.db` 服务器信息 + 密码 + 私钥文件内容（加密）；
- `todos`：待办事项（带 `sync_id` UUID 与 `reminded_at` 防重复弹窗）；
- `browser_recipes`：浏览器操作配方；
- `plugin_settings`：`plugins.enabled` 与 `plugin.<id>`；
- `cli_tools`：外部 CLI 清单、安装配方、环境变量密钥与白名单配置文件（加密）；
- `scheduled_jobs`：定时任务定义（区分 `server` / `local_device`）。

### 5.2 永不同步（严格本地）
- 聊天记录：`chat_sessions`、`chat_messages`、`chat_tool_calls`、`session_compacts`、`session_workspaces`；
- 本机环境与运行态：`workspaces` 路径、`rules`、`file_index`、`operation_logs`、`plans`、`agent_runs`、`delegation_tasks`、`deepseek_files`、`temp/`、`screenshots/`、`file_backups/`。

### 5.3 同步协议
- 全局单调递增 `rev`（实体级 Last-Write-Wins + 软删除 `deleted_at`）；
- 本地写盘后异步写入 `sync_outbox`，离线暂存、联网补推；
- WebSocket 广播 `sync.dirty`，其他在线设备自动按 `since_rev` 增量拉取。

## 6. 任务委托与会话上下文继承

- 委托发起时，桌面端 `ContextSnapshotBuilder` 打包指定 `session_id`：
  - `session_compacts` 摘要；
  - 预算裁剪后的近期消息与精简工具摘要；
  - 活跃 Skill 名称（服务端直接读本地已同步 Skill 正文）；
  - 必要文本附件。
- 同会话对同一服务端任务二次续派时，仅发 `delta_messages`；
- 服务端执行支持：`web_fetch`、`server_shell`（含同步 CLI `PATH` 与密钥 env 注入）、`load_skill` / `create_skill`、`ask_peer` / `report_checkpoint`；
- 任务完成或到达检查点时经 WS 推送桌面端，通过 `chat_queue::post_event` 以【后台通知】回流原会话；本地离线则重连后自动补收。

## 7. 外部 CLI 云管理与外部 Skill 自动云化体系

- **核心原则（Single-Active）**：
  - **单机本地模式（`local`）**：CLI 安装并运行于本机；
  - **远端服务端模式（`server`）**：CLI 统一迁移至服务端隔离目录（`$SHIGUANG_DATA/tools`）安装并**在云端独立重新登录**（不再默认跨机拷贝易受系统密钥链/OAuth 轮换影响的本机凭据文件）。
- 内置首批高频配方：`aliyun`（阿里云 CLI）、`bl`（阿里云百炼 CLI）、`feishu`（飞书 `lark-cli`）、`ve`（火山引擎 CLI）、`gh`（GitHub CLI）、`tccli`（腾讯云 CLI）；
- 通用安装策略：`builtin_recipe` / `github_release` / `npm` / `uv_tool` / `custom_script`；
- **AI 驱动的云端登录 + 浏览器授权弹窗**：
  - 外部 CLI 管理页极简呈现三态（服务端安装 / 云端登录 / 本机卸载）与关联外部 Skill；
  - 点击「云端登录」弹出专属 AI 登录聊天框，由 AI 通过服务端 PTY 交互式登录会话（`/api/v1/cli/tools/:id/login/start` 等）完成安装、引导登录与验真；
  - 遇到浏览器 OAuth / 扫码 / 设备码授权时，拾光自动弹出「云端浏览器授权弹窗」（支持一键打开浏览器、复制设备码、二维码，以及针对 `localhost:<port>` 回调的临时 SSH 端口转发）。
- **外部 Skill 自动静默云化与回退**：
  - 服务端登录验真通过后，拾光自动静默扫描并改造关联的既有外部 Skill（无损备份原文至 `.cloud-backup/SKILL.md.local`，写入云端 CLI 路由区块将桌面端调用统一路由至轻量代理工具 `run_cloud_cli`，服务端路由至 `server_shell`），若无现成 Skill 则自动封装一个标准外部 Skill 并同步全端；
  - 切回单机本地模式时自动无损还原受管外部 Skill。
- **本机 CLI 引导卸载与凭据清理**：
  - 云端登录验真通过后，UI 与 AI 主动提示可安全卸载本机 CLI（自动识别 `npm` / `winget` / `scoop` / `uv` / `pip` / 独立二进制路径）并清理白名单内的本机旧凭据目录。

## 8. 双端定时任务调度（`scheduled_jobs`）

- `execution_target = "server"`：由服务端 7×24 Cron 调度执行（支持 IANA 时区，默认 `Asia/Shanghai`），执行日志存服务端并支持 Webhook/桌面通知；
- `execution_target = "local_device"`：绑定 `target_device_id`，仅对应桌面客户端调度执行，支持 `misfire_policy`（`skip` / `run_once_on_online` / `notify_missed`），执行摘要回报服务端以便 Web 端查看；
- 切回本地模式时，`server` 任务在本地只读停跑，绝不误触发。

## 9. 自部署流程（复用 `ServerHub`）

1. 选择 `servers.db` 中已配置的 Linux 服务器；
2. SSH 探针检测架构、系统、内存、systemd 与端口；
3. SFTP 上传或远程拉取 `shiguang-server` 二进制；
4. 自动生成加密主密钥与 Bootstrap Token，写入 `/etc/shiguang/server.env` 并安装启动 `systemd` 服务；
5. 健康检查通过 → 注册本机设备 → 首次同步推送 → 自动切换至服务端模式。
