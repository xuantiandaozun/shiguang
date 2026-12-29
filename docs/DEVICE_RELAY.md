# 多设备管理：设备通道开发验证

Windows 设备端主动接入现有拾光服务端，无需配对码。同一个拾光服务端视为同一个设备管理范围：已登录该服务端的拾光桌面客户端都可看到接入的目标设备。不是公开设备目录，匿名和 Web 登录不能操作目标设备。首次接入使用现有服务端启动凭证换取专用设备凭证，设备端只保存后者。

## 调试设备端

在仓库根目录执行 `cargo build --manifest-path server/Cargo.toml --bins`。产物在 `server/target/debug/`；本地请用独立服务端数据目录。远程地址必须是 HTTPS，HTTP 只允许回环地址。

- 双击 `shiguang-device.exe` 打开设置窗口。首次填写现有服务地址、设备名称和接入凭证，点击「允许主端访问」。后续不必重新输入凭证。
- 改名：编辑名称后点「保存名称」，不必重启。关闭窗口或点击「停止访问」后，主端保留设备但显示离线；异常断网由心跳判定。
- 主端：先在「云端模式」连接同一服务端，再打开「设备管理」。在线设备可点「打开」。左侧浏览盘符和目录，右侧用已配置的模型与该设备协作。支持引用文件、读取/创建/覆写/编辑文本文件、在目标设备执行 Shell/PowerShell/argv 命令以及运行 Python 脚本（支持取消与最长 600 秒超时）。聊天仅在本次打开的管理页内保留。主端列表自动刷新。
- 凭证存于 `%LOCALAPPDATA%/ShiGuangDevice/`，身份不变，不重复添加。请勿复制或分享该目录。调试仍支持带参数启动，以及 `--rename` 单独改名。

### 设备管理与离线任务

先升级服务端，再升级桌面主端。原数据库就地增加分组、设备设置及待执行任务表，不改设备 ID、令牌。旧设备可继续访问、分组；旧协议无法执行新指令，首次需在目标电脑退出旧版并用新版替换启动，保留原应用数据目录。桌面主端共享分组及管理权限，Web 不开放。旧服务端只显示原有操作。

勾选设备后可批量移动、设置自启、更新或下线。改名和分组立即写服务端；改名同步、自启和更新支持离线排队，同设备同类型未开始任务以后一次为准。执行中不能覆盖。可取消未执行的自启和更新，失败可逐台重试。设备版本和自启是上次上报值。下线只对在线设备即时生效，不排队，关闭当前用户登录自启并退出，下次只能在目标电脑手动打开。普通掉线仍会重连。待执行任务不会唤醒设备。

### 签名更新包

- 发行环境按桌面端签名流程设置 `TAURI_SIGNING_PRIVATE_KEY` 和 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`，不要把私钥发给服务端或设备。运行 `pwsh -File scripts/build-device-exe.ps1 -Mode custom -DeviceVersion 0.1.1 -SignUpdate`，版本每次递增。仅通用无内置接入凭证的版本可作为更新包。更新到通用版后沿用本机已保存的地址和凭证。
- 将 `shiguang-device.exe`、`.exe.json` 和 `.exe.json.sig` 放在同一目录，主端选 EXE。主端、服务端及目标端均验签，主端和设备端核对 SHA-256。设备只接受更高版本，保留 `.exe.previous`，启动调用失败时恢复原文件。以设备重连上报新版本为完成依据。
- OSS 须授权原私有桶 `device-updates/` 的 PUT 和 GET；不要沿用 `transfers/` 的一天过期策略。每批上传一次，数据库仅保存对象标识和签名清单，执行时重新签发下载地址。清理历史包前确认没有离线或需重试的任务引用，当前不会自动回收。

## 接口

以下路径相对于 `/api/v1/device-relay`。设备信息保存在服务端数据目录下的 `device-relay.db`，专用凭证在服务端只存摘要。旧调试版的配对记录不会被自动公开到服务端设备目录，改用新设备端重新接入即可。

| 方法和路径 | 凭证 | 用途 |
| --- | --- | --- |
| `POST /register` | 现有启动凭证 | `{name}`，返回设备 `id`、专用 `token` |
| `PUT /name` | 专用设备凭证 | `{name}`，只改本设备名称 |
| `GET /devices` | 已登录的桌面主端凭证 | 列出目标设备、名称和在线状态 |
| `POST /devices/:id/directory` | 桌面主端凭证 | `{path}`，空路径列出盘符，最多返回 500 项 |
| `POST /devices/:id/text` | 桌面主端凭证 | `{path, operation:{kind:"read_text"|"create_text"|"edit_text", ...}}`，读写上限 256 KiB |
| `POST /devices/:id/commands` | 桌面主端凭证 | 异步在目标设备启动 Shell / argv / Python 命令，返回 `job_id` |
| `GET /commands/:job_id` | 桌面主端凭证 | 支持 `?wait_ms=` 长轮询获取命令执行状态与 `stdout`/`stderr`/`exit_code` |
| `POST /commands/:job_id/cancel` | 桌面主端凭证 | 通知目标设备终止命令进程树 |
| `DELETE /commands/:job_id` | 桌面主端凭证 | 清理已完成命令任务 |
| `DELETE /devices/:id` | 桌面主端凭证 | 移除设备并吊销其凭证 |
| `GET /ws` | 专用设备凭证 | 目标端常驻连接，不复用现有广播 |

## 文件操作与中转

在左侧进入目录点「上传」，或先选中普通文件再点「下载」「删除」。两端接收文件都先校验字节数和 SHA-256，再以不覆盖方式落盘。删除会提示目标设备名和完整路径，确认后调用目标设备的系统回收站，不支持批量操作或删除整个目录。上述动作由文件面板触发，不向模型暴露传输凭证。

小于 1 MiB 的文件走独立 HTTP 数据请求，服务端临时保存在内存中，最多 32 个在途任务。1 MiB 至 5 GiB 走成都私有 OSS `shiguang-device-relay-1462059990432848/transfers/`，两端只拿限定对象和操作的 V4 预签名链接。超过 8 MiB 的文件按 8 MiB 切成独立的临时对象，每次最多并行传 3 片。完成的分片不会因其他分片的短暂断网重新传输；单片网络异常最多重试 4 次，校验失败不会提交目标文件。按已完成分片的字节数显示各阶段进度。设备 WS 重连不取消已启动的数据传输，主端查询状态时允许最多 60 秒的临时掉线。恢复只限当前任务，不支持进程退出或服务端重启后续传。接收端确认后主端通知服务端清理全部对象，异常中断留下的 OSS 文件由已配置的 1 天生命周期规则兜底。

服务端通过环境变量 `SHIGUANG_OSS_ACCESS_KEY_ID` 和 `SHIGUANG_OSS_ACCESS_KEY_SECRET` 读取中转 RAM 凭证。只配置在服务端，不要分发给设备。本机已用当前 Windows 用户 DPAPI 保护凭证，PowerShell 7 可用 `pwsh -File scripts/start-device-server.ps1` 启动本地调试服务（默认回环地址 `127.0.0.1:18790`，数据目录 `%LOCALAPPDATA%/ShiGuangServer/data`）。设备 AI 工具已支持目录浏览、文本读写编辑、Shell/PowerShell/argv 命令执行与 Python 脚本执行。

## MCP 开放工具

`shiguang-mcp` 已通过本机桥接向 Codex / Cursor 等外部智能体直接开放设备管理通道（不暴露设备吊销、OSS 预签名 URL 及服务端凭证）：

- `list_devices`：列出已接入服务端的目标 Windows 设备（`id`、`name`、`online`）。
- `device_list_directory`：列出盘符（`path` 为空）或目录内容（最多 500 项）。
- `device_read_text` / `device_write_text` / `device_edit_text`：读取（自动 UTF-8/GBK，分页）、创建/覆写（上限 256 KiB，默认不覆盖）及精确编辑文本文件。
- `device_run_command` / `device_run_python`：在目标设备执行外部程序（推荐 `argv`）、cmd/PowerShell 或 Python 脚本（最长 600 秒），等待期间定期上报 MCP 进度并支持取消终止进程树。
- `device_upload_file` / `device_download_file`：经拾光中转/OSS 上传或下载单个普通文件（最大 5 GiB、SHA-256 校验、默认不覆盖已有文件），支持进度回报与取消。
- `device_recycle_file`：将目标设备上指定的单个普通文件移入系统回收站（不支持目录或批量删除）。
