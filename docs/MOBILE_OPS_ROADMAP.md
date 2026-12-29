# 拾光「服务端运维 + 数据库管理 + 工作区关联 + Android 移动端」演进规划

> **核心目标场景**：  
> 当某个线上/测试项目出现异常时，无需打开电脑——在手机上直接告诉拾光“XX 项目有点问题”，拾光根据**工作区关联**自动定位该项目对应的**服务器**和**数据库**，由服务端 AI 先做只读排查（查日志、查进程/端口、查库数据），定位原因后给出修复方案；若是数据库数据修复或服务器重启/清理即可解决的问题，在手机端弹出**审批卡片**，一键确认即由服务端直接执行并复查验证。

---

## 总体架构闭环

```mermaid
flowchart LR
    M["Android 原生客户端\n(扫码免登录 / 对话 / 审批 / 终端 / 查库)"]
    S["shiguang-server\n(AES-256-GCM 加密存储 + AI Agent + 审批闸门)"]
    D["拾光桌面端\n(本地工作区路径 / 配置编辑 / 同步)"]
    SRV["目标服务器\n(SSH / SFTP / PTY)"]
    DB["项目数据库\n(直连 或 经 SSH 隧道连内网库)"]

    D <-->|"增量加密同步\nservers / databases / workspaces"| S
    M <-->|"HTTPS + WS\n(device_token)"| S
    S -->|"russh / russh-sftp"| SRV
    S -->|"直连 / SSH 隧道"| DB
```

---

## 阶段一：补齐服务端 SSH / SFTP 执行层（`shiguang-server`）

### 目标
将目前仅存在于桌面端 `src-tauri/src/servers.rs` 的 SSH/SFTP 能力在 `shiguang-server` 中独立实现，复用已加密同步的 `SyncNamespace::Servers`（`ServerSyncBundle` 含密码与私钥原文）。

### 核心设计
1. **底层选型**：采用纯 Rust 异步 **`russh` + `russh-sftp`**（无 C/OpenSSL 依赖，适配 Linux `musl` 静态单二进制与 `MemoryHigh=128M` 低内存规范）。
2. **认证与安全**：
   * 支持**密码**、**私钥（含口令）**认证；明确不支持依赖本机的 `SSH Agent`。
   * 主机指纹校验与首次信任逻辑与桌面端对齐，信任后的指纹变更同步回桌面端。
   * 所有接口严禁返回明文密码/私钥；复用命令风险分级策略（只读放行、高风险/重启/删除需审批）。
3. **API 与工具**：
   * **服务器管理**：`GET/POST/PUT/DELETE /api/v1/servers`、`POST /api/v1/servers/:id/test`（修改自动写入同步域并广播 `sync.dirty`）。
   * **异步命令执行**：`POST /api/v1/servers/:id/exec` + 查询输出/取消（限流并发、日志落盘防 OOM）。
   * **交互式 PTY 终端**：`WS /api/v1/servers/:id/terminal`（支持输入、输出、resize、手机切后台短时保活与输出缓冲回放）。
   * **SFTP 文件操作**：目录列表、小文本预览、流式上传/下载（避免大文件撑爆内存）。
   * **接入服务端 AI（`agent.rs`）**：注册 `server_list`、`ssh_exec`、`sftp_list`、`sftp_read` 等工具，使 Web/飞书/未来移动端 AI 均可直接排障。

### 验收标准
* `shiguang-server` 可直接对同步过来的服务器执行命令、开交互终端、浏览日志，内存稳定在预算内。
* 桌面端新增/修改服务器后，服务端立即可用；服务端也可独立增删改并同步回桌面端。

---

## 阶段二：独立规划「数据库管理」模块（桌面端 + 服务端）

### 目标
建立独立的数据库资产管理与安全查询/运维能力，像管理服务器一样统一管理各项目的数据库连接，且**原生支持通过 SSH 隧道连接内网数据库**（生产库无需暴露公网端口）。

### 核心设计
1. **数据模型与同步**：
   * 新增同步域 `SyncNamespace::Databases`（标记为 `is_sensitive = true`，走 AES-256-GCM 静态加密）。
   * 核心字段：
     * 基础信息：`id`、`name`、`db_type`（首批支持 **MySQL / MariaDB**、**PostgreSQL**）、`env`（`prod` / `staging` / `dev`）、`host`、`port`、`database`、`username`、`password`（加密）、`ssl_mode`、`note`。
     * **SSH 隧道（关键）**：可选 `ssh_server_id`（直接引用阶段一的服务器 ID），连接时由服务端通过 `russh` `direct-tcpip` 通道转发到目标库内网端口。
     * **安全策略**：`read_only` 开关（生产库可默认开启只读保护，或要求写操作二次审批）。
2. **执行引擎（服务端优先，桌面端复用/直连）**：
   * Rust 侧采用纯异步驱动，保持无 C 依赖与低内存。
   * **安全闸门（核心）**：
     * **只读查询（`SELECT` / `SHOW` / `EXPLAIN` / `DESCRIBE`）**：自动放行，强制兜底 `LIMIT`（默认 200 行、最大 2000 行）、单次查询超时（15s）和结果字节上限。
     * **数据写入（`INSERT` / `UPDATE` / `DELETE`）**：**必须触发用户审批**；AI 发起前需附带“操作目的 + 精确 SQL + 预估影响行数”。
     * **高危拦截**：无 `WHERE` 条件的 `UPDATE`/`DELETE`、`DROP`、`TRUNCATE`、全库操作默认拒绝或要求显式强确认。
     * 审计日志：记录每次 AI/手动执行的 SQL、耗时、影响行数与审批人。
3. **桌面端 & 服务端接口**：
   * 桌面端新增「数据库」管理页（增删改、测试连接、表结构浏览、快捷 SQL 窗口，支持从项目 `application.yml` / `.env` 一键识别导入配置草稿）。
   * 服务端暴露 `GET/POST/PUT/DELETE /api/v1/databases`、`POST /api/v1/databases/:id/test`、`POST /api/v1/databases/:id/query`，并注册为服务端 AI 工具（`db_list`、`db_schema`、`db_query`、`db_execute`）。

### 验收标准
* 能够通过 SSH 隧道安全连接仅监听 `127.0.0.1` 或内网的 MySQL/PostgreSQL。
* AI 可自动查表结构与只读数据；遇到改数 SQL 时准确挂起等待用户审批，同意后执行并返回影响行数。

---

## 阶段三：优化「工作区管理」（关联服务器 + 数据库 + 云端同步）

### 目标
升级现有 `src-tauri/src/workspaces.rs`，把工作区从“纯本机代码目录备忘”升级为**跨端项目运维上下文中心**，让手机端和服务端 AI 知道“某个项目 = 哪几台服务器 + 哪个数据库 + 怎么看日志/重启”。

### 核心设计
1. **数据分层（本地私有 vs 云端同步）**：
   * 新增 `SyncNamespace::Workspaces`，同步项目级跨端元数据；**本机代码目录 `root` 保持仅本机存储**（不同电脑可映射不同本地路径，手机端不关心本地路径）。
2. **新增运维关联字段（写入 `data_json`）**：
   * `servers`：关联服务器列表，每项可附带角色与运维提示，例如：
     * `{ server_id, role: "prod-api", service_name: "order-service", log_path: "/var/log/order/app.log", restart_cmd: "systemctl restart order-service" }`
   * `databases`：关联数据库列表，每项可附带环境与用途，例如：
     * `{ database_id, role: "prod-main", note: "核心订单库，写操作必须审批" }`
   * 保留原有 `aliases`（别名匹配）、`summary`、`deploy`、`rules`、`notes`、`links`。
3. **AI 上下文自动注入**：
   * 无论在桌面端、Web 端、飞书还是手机端，只要用户提到工作区名称/别名（或直接选中该项目），服务端 AI 自动加载该项目的关联服务器摘要、关联数据库摘要、项目规则与历史排障经验。
4. **桌面端 UI 升级**：
   * 在现有「工作区」编辑页增加「关联服务器」和「关联数据库」多选与快捷运维配置区（日志路径、重启命令、常用排查指令）。

### 验收标准
* 在桌面端给某项目绑好服务器和数据库后，在服务端对话里只需说“查一下 XX 项目最近 100 行报错和订单表异常状态”，AI 能零追问直接定位对应服务器和数据库并完成排查。

---

## 阶段四：Android 原生客户端（Kotlin + Jetpack Compose）

### 目标
独立构建轻量、零跨端 SDK 依赖的 Android 原生客户端，对标 Codex / Claude Code 移动端的**异步任务流 + 审批卡片**体验，打通“手机随时排查与修复项目”的最后一公里。

### 核心设计
1. **免登录扫码绑定**：
   * 复用现有 `POST /api/v1/auth/device-invite`（`sginv_...` 一次性邀请码）。
   * 桌面端展示二维码 `{ server_url, invite_token }` → 手机扫码注册换取 `device_token` 存入 Android Keystore；支持在桌面端单点吊销。
2. **核心页面结构（4 个主 Tab）**：
   * **项目 / 对话（首页）**：按「工作区项目」一键发起排查对话（支持语音输入）、结构化审批卡片（拒绝 / 同意执行）、后台任务进度与通知推送。
   * **服务器**：服务器列表、在线探活、预设快捷指令、轻量化交互终端（带 `Ctrl`/`Tab`/`Esc`/方向键工具栏）、SFTP 目录浏览与日志文本预览。
   * **数据库**：数据库列表、表结构速查、快捷只读查询与结果卡片浏览。
   * **设备 & 定时任务**：复用 `device-relay` 查看/操作在线的 Windows 电脑；查看定时任务执行记录与告警。
3. **工程目录**：
   * 独立放在 `mobile/android/`（标准 Gradle + Kotlin + Jetpack Compose），与现有桌面端和服务端构建互不干扰。

---

## 里程碑进度

| 阶段 | 状态 | 核心产出 |
| :--- | :--- | :--- |
| **阶段一** | 已完成 | `shiguang-server` 服务端 SSH/SFTP 执行层 + AI 工具 |
| **阶段二** | 已完成 | 数据库管理模块（MySQL/PostgreSQL + SSH 隧道 + 读写审批闸门 + 桌面端类 Navicat 界面） |
| **阶段三** | 已完成 | 工作区关联服务器 & 数据库 + 云端同步 |
| **阶段四** | 已完成 | Android 原生客户端（`mobile/android/`，扫码配对 + 对话审批 + 运维工具 + 已产出 Debug APK） |
