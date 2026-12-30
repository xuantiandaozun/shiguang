//! Stdio MCP entry point for Codex and Cursor. The desktop app owns all task execution.
#[path = "../mcp_control.rs"]
mod control;
#[path = "../device_tools.rs"]
mod device_tools;
#[path = "../server_tools.rs"]
mod server_tools;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{watch, Mutex},
};

type SharedStdout = Arc<Mutex<tokio::io::Stdout>>;
type ActiveRequests = Arc<Mutex<HashMap<String, watch::Sender<bool>>>>;

#[derive(Clone)]
struct RequestContext {
    stdout: SharedStdout,
    progress_token: Option<Value>,
    cancel_rx: watch::Receiver<bool>,
}

impl RequestContext {
    fn is_cancelled(&self) -> bool {
        *self.cancel_rx.borrow()
    }

    async fn write_message(&self, msg: &Value) {
        let mut out = self.stdout.lock().await;
        let _ = out.write_all(msg.to_string().as_bytes()).await;
        let _ = out.write_all(b"\n").await;
        let _ = out.flush().await;
    }

    async fn notify_progress(&self, progress: u64, total: Option<u64>, message: &str) {
        let Some(token) = &self.progress_token else {
            return;
        };
        let mut params = json!({
            "progressToken": token,
            "progress": progress,
            "message": message,
        });
        if let Some(total) = total {
            params["total"] = json!(total);
        }
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": params,
        });
        self.write_message(&notification).await;
    }
}

fn request_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        other => format!("v:{other}"),
    }
}

fn bridge_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        // 本机桥接不能走代理：终端里的 HTTP_PROXY（如 Clash）会把 127.0.0.1 请求转出去，
        // 代理一出问题就返回非 JSON 的 502，表现为“响应解析失败”。
        reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(360))
            .build()
            .expect("build loopback http client")
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    // 每个请求单独处理：ask_main / wait_remote_task 可能阻塞较长时间，不能卡住 ping 等其它请求。
    let stdout: SharedStdout = Arc::new(Mutex::new(tokio::io::stdout()));
    let active: ActiveRequests = Arc::new(Mutex::new(HashMap::new()));
    while let Some(line) = lines.next_line().await? {
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(id) = req.get("id").cloned() else {
            if req.get("method").and_then(Value::as_str) == Some("notifications/cancelled") {
                if let Some(target_id) = req.pointer("/params/requestId") {
                    let key = request_id_key(target_id);
                    if let Some(tx) = active.lock().await.get(&key) {
                        let _ = tx.send(true);
                    }
                }
            }
            continue;
        };
        let id_key = request_id_key(&id);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        active.lock().await.insert(id_key.clone(), cancel_tx);
        let progress_token = req.pointer("/params/_meta/progressToken").cloned();
        let ctx = RequestContext {
            stdout: stdout.clone(),
            progress_token,
            cancel_rx,
        };
        let active_clone = active.clone();
        tokio::spawn(async move {
            let outcome = handle(&req, ctx.clone()).await;
            active_clone.lock().await.remove(&id_key);
            if ctx.is_cancelled() {
                return;
            }
            let response = match outcome {
                Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
                Err(e) => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":e.to_string()}})
                }
            };
            ctx.write_message(&response).await;
        });
    }
    Ok(())
}

/// 外派模式：拾光启动 Claude Code / Codex 时通过环境变量指定运行编号，只暴露回问主 AI 的两个工具。
fn agent_run() -> Option<String> {
    std::env::var("SHIGUANG_AGENT_RUN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn agent_tools() -> Vec<Value> {
    vec![
        json!({"name":"ask_main","description":"向拾光（外派你的主助手，背后是用户）提问并等待回答。用于：需求不清、需要扩大改动范围、要动线上数据或装新依赖、需要线上/浏览器实测结果、需要用户决定的事。问题要具体，给出你倾向的方案和理由。调用会阻塞直到拾光回答。","inputSchema":{"type":"object","properties":{"question":{"type":"string"},"context":{"type":"string","description":"可选：已查到的事实、候选方案"}},"required":["question"]}}),
        json!({"name":"report_checkpoint","description":"到达任务约定的关键节点时汇报并等待拾光审核；拾光回复后按回复继续（可能是继续、调整范围或停止）。","inputSchema":{"type":"object","properties":{"milestone":{"type":"string"},"done":{"type":"string","description":"已完成的内容"},"evidence":{"type":"string","description":"证据：测试/构建结果、关键 diff"},"next":{"type":"string","description":"打算的下一步"}},"required":["milestone","done"]}}),
    ]
}

async fn call_agent_tool(run: &str, name: &str, args: Value, mut ctx: RequestContext) -> Result<Value> {
    let kind = match name {
        "ask_main" => "ask",
        "report_checkpoint" => "checkpoint",
        _ => return Err(anyhow!("未知工具")),
    };
    let asked = bridge(json!({"action":"agent_ask","id":run,"kind":kind,"payload":args})).await?;
    if let Some(answer) = asked.get("answer").and_then(Value::as_str) {
        return Ok(json!(answer));
    }
    let qid = asked
        .get("qid")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("拾光没有受理这个问题"))?
        .to_string();
    let start = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = ctx.cancel_rx.changed() => {
                if ctx.is_cancelled() {
                    return Err(anyhow!("请求已取消"));
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
        }
        let polled = match bridge(json!({"action":"agent_poll","id":run,"qid":qid})).await {
            Ok(v) => v,
            Err(_) if start.elapsed().as_secs() < 1800 => continue,
            Err(e) => return Err(e),
        };
        if let Some(answer) = polled.get("answer").and_then(Value::as_str) {
            return Ok(json!(answer));
        }
        if polled.get("cancelled").and_then(Value::as_bool) == Some(true) {
            return Err(anyhow!("外派任务已被中断，请停止工作并简短总结当前进度"));
        }
        if start.elapsed().as_secs() >= 1800 {
            return Ok(json!("拾光 30 分钟内没有回答。请按现有信息做最稳妥的选择，并在最终总结里写明这个待确认的问题。"));
        }
    }
}

async fn handle(req: &Value, ctx: RequestContext) -> Result<Value> {
    if let Some(run) = agent_run() {
        return match req.get("method").and_then(Value::as_str).unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion":"2025-11-25",
                "capabilities":{"tools":{}},
                "serverInfo":{"name":"shiguang","version":env!("CARGO_PKG_VERSION")},
                "instructions":"你是拾光外派的编码智能体。需要决定、需要线上实测或需求不清时用 ask_main 提问；到约定的关键节点用 report_checkpoint 汇报。两者都会阻塞到拾光回复。"
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools":agent_tools()})),
            "tools/call" => {
                let params = req.get("params").ok_or_else(|| anyhow!("missing params"))?;
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match call_agent_tool(&run, name, args, ctx).await {
                    Ok(answer) => {
                        let text = answer
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| answer.to_string());
                        Ok(json!({"content":[{"type":"text","text":text}]}))
                    }
                    Err(e) => Ok(json!({"isError":true,"content":[{"type":"text","text":e.to_string()}]})),
                }
            }
            _ => Err(anyhow!("method not found")),
        };
    }
    match req.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => Ok(json!({
            "protocolVersion":"2025-11-25",
            "capabilities":{"tools":{}},
            "serverInfo":{"name":"shiguang-delegation","version":env!("CARGO_PKG_VERSION")},
            "instructions":"网页和桌面软件默认直接操控：由 MCP 客户端调用 browser_* 或 desktop_*，观察结果并决定下一步，无需创建委托。用户明确指定直接操作或委托时遵从用户，不擅自切换。委托时用 delegate_to_shiguang 让拾光自主执行。两种方式可并行处理独立目标，勿争用同一页面、窗口或输入焦点；操作前核实授权和目标，结果不明先核实，勿重复提交。远程 Windows 设备管理通道直接调用 list_devices 及 device_* 工具（列目录、读写/编辑文本、执行命令或 Python 脚本、上传下载文件、移入回收站），无需委托模型；先用 list_devices 核对设备编号与在线状态，长命令和大文件传输会自动汇报进度并支持取消。服务器操作直接使用 list_servers/ssh_exec/sftp_* 等工具，不需要委托模型；ssh_exec/sftp_upload/sftp_download 在拾光后台保持长连接与自动保活（SFTP 断线可自动续传）并返回 task_id，用 wait_remote_task 等待（返回 running 表示仍在后台运行，复用原 task_id 继续等待即可，勿重复执行或重传）；需要主动中止或断开连接时调用 cancel_remote_task。已有密码不会自动返回；首次连接自动记住主机指纹，无需人工确认；指纹变化且未允许自动连接时才需在服务器页核对；取消或断线后远程命令可能继续，先核实状态再操作。云端托管 CLI（如 aliyun / bl / feishu / ve / gh / tccli 等）可直接调用 run_cloud_cli 在拾光云端服务端执行，支持多账户隔离，无需本机安装或委托模型。拾光技能（Skills）仅在用户明确要求调用、查询或使用拾光 skill/技能时按需触发（普通任务不要主动扫描）：先用 list_shiguang_skills（可带 query 关键词）查询，再用 get_shiguang_skill 读取完整说明和脚本清单；包含脚本的技能可直接用 run_shiguang_skill_program 执行；技能涉及网页或桌面时同样优先直接操控。新目标才使用 delegate_to_shiguang，goal 必须明确对象、环境、验收标准、输出绝对路径和范围；复杂任务约定少量关键节点并用 wait_shiguang_delegation/reply/resume 跟进原 id。"
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools":tool_list().await})),
        "tools/call" => {
            let params = req.get("params").ok_or_else(|| anyhow!("missing params"))?;
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let output = call(name, args, ctx).await;
            match output {
                Ok(data) if control::plugin(name).is_some() => control_result(data),
                Ok(data) if device_tools::is_device_tool(name) || name == "run_cloud_cli" => {
                    Ok(json!({"content":[{"type":"text","text":data.to_string()}],"structuredContent":{"data":data}}))
                }
                Ok(data) => {
                    let data = with_continuation(data);
                    Ok(json!({"content":[{"type":"text","text":data.to_string()}],"structuredContent":{"data":data}}))
                }
                Err(e) => Ok(json!({"isError":true,"content":[{"type":"text","text":e.to_string()}]})),
            }
        }
        _ => Err(anyhow!("method not found")),
    }
}

/// 服务器工具的说明以 servers 插件为准（主程序运行时向它获取，改插件即生效）；
/// 主程序未运行时退回编译时的副本。
async fn server_tool_definitions() -> Vec<Value> {
    match bridge(json!({"action":"server_tool_definitions"})).await {
        Ok(value) => match value.get("tools").and_then(Value::as_array) {
            Some(tools) if !tools.is_empty() => tools.clone(),
            _ => server_tools::definitions(),
        },
        Err(_) => server_tools::definitions(),
    }
}

fn control_result(mut response: Value) -> Result<Value> {
    // Page content can itself contain id/status/error. Never interpret it as a task.
    let data = response.get_mut("data").ok_or_else(|| anyhow!("拾光未返回直接操控结果，请核对桌面端版本"))?.take();
    let mut content = vec![json!({"type":"text", "text":data.to_string()})];
    if response["png"].is_string() {
        content.push(json!({"type":"image", "mimeType":"image/png", "data":response["png"].take()}));
    }
    Ok(json!({"content":content, "structuredContent":{"data":data}}))
}

async fn control_tool_definitions() -> Vec<Value> {
    if let Ok(mut live) = bridge(json!({"action":"control_tool_definitions"})).await {
        if let Value::Array(tools) = live["tools"].take() {
            return tools;
        }
    }
    // Clients may cache tools/list before the desktop app starts. Execution always
    // checks the live plugin and enabled registry again, even for cached schemas.
    [include_str!("../../plugins/browser/tools.json"), include_str!("../../plugins/desktop/tools.json")]
        .into_iter()
        .flat_map(|raw| serde_json::from_str::<Vec<Value>>(raw).expect("invalid control plugin tools.json"))
        .filter_map(|tool| control::definition(&tool))
        .collect()
}

async fn device_tool_definitions() -> Vec<Value> {
    match bridge(json!({"action":"device_tool_definitions"})).await {
        Ok(value) => match value.get("tools").and_then(Value::as_array) {
            Some(tools) if !tools.is_empty() => tools.clone(),
            _ => device_tools::definitions(),
        },
        Err(_) => device_tools::definitions(),
    }
}

async fn tool_list() -> Vec<Value> {
    let mut tools = control_tool_definitions().await;
    tools.extend(delegation_tools());
    tools.extend(skill_tools());
    tools.extend(cloud_cli_tools());
    tools.extend(server_tool_definitions().await);
    tools.extend(device_tool_definitions().await);
    tools
}

fn cloud_cli_tools() -> Vec<Value> {
    vec![json!({
        "name": "run_cloud_cli",
        "description": "在拾光云端服务端执行已登录的外部 CLI 命令（如 aliyun / bl / feishu / ve / gh / tccli），支持多账户隔离（通过 account 指定账户 ID 或名称如“个人”“公司”，留空走默认账户），无需本机安装该 CLI。当关联技能说明提示使用 run_cloud_cli 或目标 CLI 托管在拾光云端时，直接调用本工具。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "tool_id": {
                    "type": "string",
                    "description": "工具 ID，如 aliyun / bl / feishu / ve / gh / tccli"
                },
                "command": {
                    "type": "string",
                    "description": "要在云端隔离环境执行的完整 CLI 命令，例如 'aliyun ecs DescribeInstances' 或 'bl auth status'"
                },
                "account": {
                    "type": "string",
                    "description": "可选：指定使用的云端账户 ID 或名称（如 'default'、'company'、'个人'、'公司'），留空则使用默认账户"
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 5,
                    "maximum": 180,
                    "description": "可选超时秒数（5~180，默认 60）"
                }
            },
            "required": ["tool_id", "command"],
            "additionalProperties": false
        }
    })]
}

fn delegation_tools() -> Vec<Value> {
    vec![
        json!({"name":"delegate_to_shiguang","description":"用户指定委托或需要拾光自主执行时，为新目标创建精准委托。网页/桌面默认直接用 browser_* / desktop_*，不必委托。goal 写清对象/环境、必要上下文、允许与排除范围、完成标准、产出绝对路径及关键节点。缺项先由委托方补齐，不让拾光主动搜源码/全盘找文件。约定节点要求 report_checkpoint 回传证据并暂停审核。已有任务用原 id reply/resume 继续。","inputSchema":{"type":"object","properties":{"title":{"type":"string"},"goal":{"type":"string"},"origin":{"type":"string"}},"required":["goal"]}}),
        json!({"name":"wait_shiguang_delegation","description":"挂起等待关键节点、问题或结果，返回任务状态及 checkpoint，不重复返回完整历史。waiting_peer 时审核结果/证据/下一步，用 reply 批准限定阶段或及时纠偏；常规阶段自主执行，不逐次监控。running 超时继续等待，勿新建。","inputSchema":{"type":"object","properties":{"id":{"type":"string"},"timeout_seconds":{"type":"integer","minimum":1,"maximum":180}},"required":["id"]}}),
        json!({"name":"get_shiguang_delegation","description":"读取一项委托的状态及完整交流记录。","inputSchema":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}}),
        json!({"name":"list_shiguang_delegations","description":"列出拾光中的委托任务。","inputSchema":{"type":"object","properties":{}}}),
        json!({"name":"reply_shiguang_delegation","description":"回答上下文问题、审核关键节点或纠偏原任务。节点通过说明下一阶段范围；跑偏明确停止的动作、正确对象/事实/路径和下次节点。正在运行时会中断本轮并沿用原历史执行修正。不能代答 waiting_user。","inputSchema":{"type":"object","properties":{"id":{"type":"string"},"content":{"type":"string"}},"required":["id","content"]}}),
        json!({"name":"resume_shiguang_delegation","description":"继续 blocked/error 的原委托，保留原 id、目标和全部历史。步骤预算耗尽可不填 content；缺信息或出错先补充事实/修复意见。running 时直接返回当前任务，不中断或重启；waiting_peer 用 reply 回答，waiting_user 等用户。不要在相同阻碍下无限续跑。","inputSchema":{"type":"object","properties":{"id":{"type":"string"},"content":{"type":"string"}},"required":["id"]}}),
        json!({"name":"cancel_shiguang_delegation","description":"中断一项委托任务。","inputSchema":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}}),
    ]
}

fn skill_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_shiguang_skills",
            "description": "按需查询拾光中已启用的技能（Skills）目录及可执行脚本清单，支持关键词过滤（如“长虹白名单”）。仅在用户明确要求调用、查询或使用拾光 skill/技能时调用；普通任务不要主动扫描或触发。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "可选：按关键词筛选技能（匹配名称与描述，支持中文无空格复合词，如“长虹白名单”）"
                    },
                    "include_disabled": {
                        "type": "boolean",
                        "description": "默认 false：仅返回已启用的技能"
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_shiguang_skill",
            "description": "读取指定拾光技能的完整 SKILL.md 说明及附属脚本/资源列表；传 resource_path 时读取该技能目录内的指定资源文本。仅在 list_shiguang_skills 命中后调用。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "技能名称（来自 list_shiguang_skills 返回的 name）"
                    },
                    "resource_path": {
                        "type": "string",
                        "description": "可选：技能目录内的相对文件路径（如 scripts/refresh-sg-ssh-ip.ps1）"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "run_shiguang_skill_program",
            "description": "直接执行指定拾光技能目录内的脚本/程序（对应 SKILL.md 中的 run_skill_program）。支持 python/node/powershell/direct，省略 runtime 时按扩展名自动识别。需先读取该技能说明并按其参数规范调用。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "技能名称"
                    },
                    "entry": {
                        "type": "string",
                        "description": "技能目录内的相对入口路径（如 scripts/refresh-sg-ssh-ip.ps1）"
                    },
                    "runtime": {
                        "type": "string",
                        "enum": ["python", "node", "powershell", "direct"],
                        "description": "可选：运行环境，省略时根据入口文件扩展名自动推断"
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选：传给脚本的参数列表"
                    },
                    "stdin": {
                        "type": "string",
                        "description": "可选：标准输入文本"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 300,
                        "description": "可选：超时秒数（默认 60，最大 300）"
                    }
                },
                "required": ["name", "entry"],
                "additionalProperties": false
            }
        }),
    ]
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GiB", b / GB)
    } else if b >= MB {
        format!("{:.2} MiB", b / MB)
    } else if b >= KB {
        format!("{:.1} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_remote_progress(view: &Value, elapsed_secs: u64) -> (u64, Option<u64>, String) {
    let task = view.get("task").unwrap_or(view);
    let kind = task.get("kind").and_then(Value::as_str).unwrap_or("remote");
    let status = task.get("status").and_then(Value::as_str).unwrap_or("running");
    let bytes = task.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let total = task.get("total_bytes").and_then(Value::as_u64);
    if matches!(kind, "sftp_upload" | "sftp_download") {
        let msg = match total {
            Some(t) if t > 0 => {
                let pct = ((bytes as f64 / t as f64) * 100.0).min(100.0);
                format!(
                    "{kind} ({status}): {} / {} ({pct:.1}%, {elapsed_secs}s)",
                    format_bytes(bytes),
                    format_bytes(t)
                )
            }
            _ => format!("{kind} ({status}): {} ({elapsed_secs}s)", format_bytes(bytes)),
        };
        (bytes, total, msg)
    } else {
        let next_offset = view.get("next_offset").and_then(Value::as_u64).unwrap_or(0);
        let msg = format!("{kind} ({status}): {elapsed_secs}s, log {next_offset} B");
        (elapsed_secs, None, msg)
    }
}

async fn wait_remote_task(args: Value, mut ctx: RequestContext) -> Result<Value> {
    let task_id = args
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("缺少参数 task_id"))?
        .to_string();
    let output_offset = args.get("output_offset").and_then(Value::as_u64);
    let default_timeout = if ctx.progress_token.is_some() { 60 } else { 25 };
    let timeout = args
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(default_timeout)
        .clamp(1, 300);
    let start = tokio::time::Instant::now();
    let mut last_progress = tokio::time::Instant::now() - Duration::from_secs(10);
    let mut consecutive_errors = 0u32;

    loop {
        if ctx.is_cancelled() {
            return Err(anyhow!("等待已取消；远程任务仍在拾光后台运行，可用 get_remote_task 查看或 cancel_remote_task 主动断开"));
        }
        let mut req_args = json!({"task_id": task_id});
        if let Some(off) = output_offset {
            req_args["output_offset"] = json!(off);
        }
        let view = match bridge(json!({
            "action": "server_tool",
            "name": "get_remote_task",
            "arguments": req_args
        }))
        .await
        {
            Ok(v) => {
                consecutive_errors = 0;
                v
            }
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors >= 3 || start.elapsed().as_secs() >= timeout {
                    return Err(e);
                }
                tokio::select! {
                    _ = ctx.cancel_rx.changed() => {
                        if ctx.is_cancelled() {
                            return Err(anyhow!("等待已取消"));
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
                }
                continue;
            }
        };
        let status = view
            .pointer("/task/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let elapsed = start.elapsed().as_secs();
        if status != "running" || elapsed >= timeout {
            return Ok(view);
        }
        if last_progress.elapsed() >= Duration::from_secs(3) {
            let (progress, total, msg) = format_remote_progress(&view, elapsed);
            ctx.notify_progress(progress, total, &msg).await;
            last_progress = tokio::time::Instant::now();
        }
        let remain = Duration::from_secs(timeout).saturating_sub(start.elapsed());
        let step = remain.min(Duration::from_millis(1000));
        if step.is_zero() {
            return Ok(view);
        }
        tokio::select! {
            _ = ctx.cancel_rx.changed() => {
                if ctx.is_cancelled() {
                    return Err(anyhow!("等待已取消"));
                }
            }
            _ = tokio::time::sleep(step) => {}
        }
    }
}

async fn run_device_command(name: &str, args: Value, mut ctx: RequestContext) -> Result<Value> {
    if ctx.is_cancelled() {
        return Err(anyhow!("已取消目标设备命令"));
    }
    let started = bridge(json!({
        "action": "device_command_start",
        "name": name,
        "arguments": args
    }))
    .await?;
    let job_id = started
        .get("job_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("拾光未返回有效的设备命令编号"))?
        .to_string();
    let timeout_secs = started
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .clamp(1, 600);
    let start = tokio::time::Instant::now();
    let hard_deadline = start + Duration::from_secs(timeout_secs + 30);
    let mut last_progress = tokio::time::Instant::now() - Duration::from_secs(10);
    let mut disconnected: Option<tokio::time::Instant> = None;

    let outcome = loop {
        if ctx.is_cancelled() {
            let _ = bridge(json!({"action":"device_command_cancel","job_id":job_id})).await;
            break Err(anyhow!("已取消目标设备命令"));
        }
        if tokio::time::Instant::now() >= hard_deadline {
            let _ = bridge(json!({"action":"device_command_cancel","job_id":job_id})).await;
            break Err(anyhow!("等待目标设备命令超时，已尝试终止进程"));
        }
        let poll_fut = bridge(json!({
            "action": "device_command_poll",
            "job_id": job_id,
            "wait_ms": 3000
        }));
        let reply = tokio::select! {
            biased;
            _ = ctx.cancel_rx.changed() => {
                if ctx.is_cancelled() {
                    let _ = bridge(json!({"action":"device_command_cancel","job_id":job_id})).await;
                    break Err(anyhow!("已取消目标设备命令"));
                }
                continue;
            }
            res = poll_fut => res,
        };
        match reply {
            Ok(mut data) => {
                disconnected = None;
                if data.get("finished").and_then(Value::as_bool) == Some(true) {
                    if let Some(obj) = data.as_object_mut() {
                        obj.remove("finished");
                    }
                    break Ok(data);
                }
                let elapsed = start.elapsed().as_secs();
                if last_progress.elapsed() >= Duration::from_secs(3) {
                    let tail_bytes = data
                        .get("output_tail_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    ctx.notify_progress(
                        elapsed,
                        Some(timeout_secs),
                        &format!("{name} running: {elapsed}s (live output {tail_bytes} B)"),
                    )
                    .await;
                    last_progress = tokio::time::Instant::now();
                }
            }
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("设备已离线") || msg.contains("无法连接拾光服务端") {
                    let since = disconnected.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() > Duration::from_secs(20) {
                        break Err(anyhow!("{msg}，命令结果未知"));
                    }
                    tokio::select! {
                        biased;
                        _ = ctx.cancel_rx.changed() => {
                            if ctx.is_cancelled() {
                                let _ = bridge(json!({"action":"device_command_cancel","job_id":job_id})).await;
                                break Err(anyhow!("已取消目标设备命令"));
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                } else {
                    break Err(err);
                }
            }
        }
    };
    let _ = bridge(json!({"action":"device_command_finish","job_id":job_id})).await;
    outcome
}

async fn run_device_transfer(name: &str, args: Value, mut ctx: RequestContext) -> Result<Value> {
    if ctx.is_cancelled() {
        return Err(anyhow!("已取消设备文件传输"));
    }
    let started = bridge(json!({
        "action": "device_transfer_start",
        "name": name,
        "arguments": args
    }))
    .await?;
    let transfer_id = started
        .get("transfer_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("拾光未返回有效的设备传输编号"))?
        .to_string();
    let start = tokio::time::Instant::now();
    let mut last_progress = tokio::time::Instant::now() - Duration::from_secs(10);
    let mut consecutive_errors = 0u32;

    loop {
        if ctx.is_cancelled() {
            let _ = bridge(json!({"action":"device_transfer_cancel","transfer_id":transfer_id})).await;
            return Err(anyhow!("已取消设备文件传输"));
        }
        let view = match bridge(json!({
            "action": "device_transfer_poll",
            "transfer_id": transfer_id
        }))
        .await
        {
            Ok(v) => {
                consecutive_errors = 0;
                v
            }
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors >= 3 {
                    return Err(e);
                }
                tokio::select! {
                    biased;
                    _ = ctx.cancel_rx.changed() => {
                        if ctx.is_cancelled() {
                            let _ = bridge(json!({"action":"device_transfer_cancel","transfer_id":transfer_id})).await;
                            return Err(anyhow!("已取消设备文件传输"));
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                continue;
            }
        };
        match view.get("status").and_then(Value::as_str).unwrap_or("") {
            "done" => return Ok(view.get("result").cloned().unwrap_or(view)),
            "failed" | "cancelled" => {
                let err = view
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("设备文件传输失败");
                return Err(anyhow!(err.to_string()));
            }
            _ => {
                if last_progress.elapsed() >= Duration::from_secs(3) {
                    let done = view.get("done").and_then(Value::as_u64).unwrap_or(0);
                    let total = view.get("total").and_then(Value::as_u64);
                    let text = view
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("transferring");
                    let elapsed = start.elapsed().as_secs();
                    ctx.notify_progress(done, total, &format!("{name}: {text} ({elapsed}s)"))
                        .await;
                    last_progress = tokio::time::Instant::now();
                }
                tokio::select! {
                    biased;
                    _ = ctx.cancel_rx.changed() => {
                        if ctx.is_cancelled() {
                            let _ = bridge(json!({"action":"device_transfer_cancel","transfer_id":transfer_id})).await;
                            return Err(anyhow!("已取消设备文件传输"));
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn call(name: &str, args: Value, mut ctx: RequestContext) -> Result<Value> {
    if control::plugin(name).is_some() {
        if ctx.is_cancelled() { return Err(anyhow!("直接操控已取消")); }
        return bridge(json!({"action":"control_tool", "name":name, "arguments":args})).await;
    }
    if matches!(name, "device_run_command" | "device_run_python") {
        return run_device_command(name, args, ctx).await;
    }
    if matches!(name, "device_upload_file" | "device_download_file") {
        return run_device_transfer(name, args, ctx).await;
    }
    if device_tools::is_device_tool(name) {
        if ctx.is_cancelled() { return Err(anyhow!("设备操作已取消")); }
        return bridge(json!({"action":"device_tool", "name":name, "arguments":args})).await;
    }
    if name == "wait_remote_task" {
        return wait_remote_task(args, ctx).await;
    }
    let get = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    match name {
        "list_shiguang_skills" => {
            bridge(json!({
                "action": "list_skills",
                "query": args.get("query").and_then(Value::as_str),
                "include_disabled": args.get("include_disabled").and_then(Value::as_bool).unwrap_or(false),
            }))
            .await
        }
        "get_shiguang_skill" => {
            bridge(json!({
                "action": "get_skill",
                "name": get("name"),
                "resource_path": args.get("resource_path").and_then(Value::as_str),
            }))
            .await
        }
        "run_shiguang_skill_program" => {
            bridge(json!({
                "action": "run_skill_program",
                "arguments": args,
            }))
            .await
        }
        "run_cloud_cli" => {
            if ctx.is_cancelled() {
                return Err(anyhow!("云端 CLI 执行已取消"));
            }
            let fut = bridge(json!({
                "action": "run_cloud_cli",
                "arguments": args,
            }));
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut ctx.cancel_rx) => Err(anyhow!("云端 CLI 执行已取消")),
                res = fut => res,
            }
        }
        "delegate_to_shiguang" => {
            bridge(json!({"action":"create","title":get("title"),"goal":get("goal"),"origin":get("origin")})).await
        }
        "get_shiguang_delegation" => bridge(json!({"action":"get","id":get("id")})).await,
        "list_shiguang_delegations" => bridge(json!({"action":"list"})).await,
        "reply_shiguang_delegation" => {
            bridge(json!({"action":"reply","id":get("id"),"content":get("content")})).await
        }
        "resume_shiguang_delegation" => {
            bridge(json!({"action":"resume","id":get("id"),"content":get("content")})).await
        }
        "cancel_shiguang_delegation" => bridge(json!({"action":"cancel","id":get("id")})).await,
        "wait_shiguang_delegation" => {
            let id = get("id");
            let default_timeout = if ctx.progress_token.is_some() { 60 } else { 25 };
            let timeout = args
                .get("timeout_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(default_timeout)
                .clamp(1, 180);
            let start = tokio::time::Instant::now();
            let mut last_progress = tokio::time::Instant::now() - Duration::from_secs(10);
            loop {
                if ctx.is_cancelled() {
                    return Err(anyhow!("等待已取消"));
                }
                let view = bridge(json!({"action":"get","id":id})).await?;
                let status = view
                    .pointer("/task/status")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let elapsed = start.elapsed().as_secs();
                if status != "running" || elapsed >= timeout {
                    return Ok(wait_update(view));
                }
                if last_progress.elapsed() >= Duration::from_secs(3) {
                    ctx.notify_progress(
                        elapsed,
                        None,
                        &format!("delegation running: {elapsed}s"),
                    )
                    .await;
                    last_progress = tokio::time::Instant::now();
                }
                tokio::select! {
                    _ = ctx.cancel_rx.changed() => {
                        if ctx.is_cancelled() {
                            return Err(anyhow!("等待已取消"));
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(750)) => {}
                }
            }
        }
        _ => {
            if server_tool_definitions()
                .await
                .iter()
                .any(|t| t["name"].as_str() == Some(name))
            {
                return bridge(json!({"action":"server_tool","name":name,"arguments":args})).await;
            }
            Err(anyhow!("未知工具"))
        }
    }
}

fn wait_update(mut view: Value) -> Value {
    if let Some(object) = view.as_object_mut() {
        object.remove("messages");
        object.insert(
            "history_available_via".to_string(),
            json!("get_shiguang_delegation"),
        );
    }
    view
}

fn with_continuation(mut data: Value) -> Value {
    if let Some(items) = data.as_array_mut() {
        for item in items {
            *item = with_continuation(item.take());
        }
        return data;
    }
    let task = data.get("task").unwrap_or(&data);
    if task.get("server_id").is_some() && task.get("kind").is_some() {
        if task.get("status").and_then(Value::as_str) == Some("running") {
            if let Some(id) = task.get("id").and_then(Value::as_str) {
                let next = json!({
                    "tool": "wait_remote_task",
                    "arguments": {"task_id": id},
                    "reuse_existing": true,
                    "cancel_tool": "cancel_remote_task",
                    "hint": "任务仍在拾光后台持续运行，复用原 task_id 调用 wait_remote_task 继续等待，勿重复执行命令或传输；如需主动中止并断开 SSH/SFTP，调用 cancel_remote_task。"
                });
                data["continuation"] = next;
            }
        }
        return data;
    }
    let Some(id) = task.get("id").and_then(Value::as_str) else {
        return data;
    };
    let status = task.get("status").and_then(Value::as_str).unwrap_or("");
    let (tool, hint) = match status {
        "running" => ("wait_shiguang_delegation", "继续等待原任务，勿新建委托。"),
        "waiting_peer" => ("reply_shiguang_delegation", "检查 checkpoint/question：关键节点需核对结果、证据和下一步，通过后明确继续范围；发现跑偏立即纠正原任务。缺上下文则提供准确事实，勿让拾光自行扩大搜索。"),
        "waiting_user" => ("wait_shiguang_delegation", "等待用户回答，委托方不可代答。"),
        "blocked" | "error" => ("resume_shiguang_delegation", "先检查 result 中的阻碍，补充信息或修复后复用原任务；步骤耗尽可直接继续。不要重新创建委托或无限重试。"),
        _ => return data,
    };
    let continuation = json!({"task_id":id,"tool":tool,"arguments":{"id":id},"reuse_existing":true,"hint":hint});
    data["continuation"] = continuation;
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_tasks_wait_with_remote_task_id() {
        let output = with_continuation(json!({"task_id":"remote-one","task":{"id":"remote-one","server_id":"server-one","kind":"ssh_exec","status":"running"}}));
        assert_eq!(output["continuation"]["tool"], "wait_remote_task");
        assert_eq!(output["continuation"]["arguments"]["task_id"], "remote-one");
        assert_eq!(output["continuation"]["cancel_tool"], "cancel_remote_task");
        for status in ["failed", "cancelled", "unknown", "done"] {
            assert!(with_continuation(json!({"id":"remote-one","server_id":"server-one","kind":"sftp_upload","status":status})).get("continuation").is_none());
        }
    }

    #[test]
    fn waiting_returns_checkpoint_without_repeated_history() {
        let view = wait_update(json!({"task":{"id":"one","status":"waiting_peer","question":"请审核"},"checkpoint":{"milestone":"对象确认","next_step":"执行验收"},"messages":[{"content":"large tool history"}]}));
        assert!(view.get("messages").is_none());
        assert_eq!(view["checkpoint"]["milestone"], "对象确认");
        assert_eq!(view["task"]["question"], "请审核");
        let output = with_continuation(view);
        assert_eq!(output["continuation"]["tool"], "reply_shiguang_delegation");
        assert_eq!(output["continuation"]["arguments"]["id"], "one");
    }

    #[test]
    fn recoverable_states_direct_clients_to_original_task() {
        for status in ["blocked", "error"] {
            let view = with_continuation(json!({"task":{"id":"original","status":status},"messages":[{"content":"existing"}]}));
            assert_eq!(output_tool(&view), "resume_shiguang_delegation");
            assert_eq!(view["continuation"]["arguments"]["id"], "original");
            assert_eq!(view["messages"][0]["content"], "existing");
        }
    }

    fn output_tool(v: &Value) -> &str {
        v["continuation"]["tool"].as_str().unwrap_or("")
    }

    #[test]
    fn user_confirmation_and_terminal_tasks_are_not_resumed() {
        let waiting = with_continuation(json!({"id":"one","status":"waiting_user"}));
        assert_eq!(waiting["continuation"]["tool"], "wait_shiguang_delegation");
        for status in ["complete", "cancelled"] {
            assert!(with_continuation(json!({"id":"one","status":status})).get("continuation").is_none());
        }
        let list = with_continuation(json!([{"id":"one","status":"blocked"}]));
        assert_eq!(list[0]["continuation"]["task_id"], "one");
    }

    #[test]
    fn skill_tools_are_on_demand_and_well_formed() {
        let tools = skill_tools();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "list_shiguang_skills",
                "get_shiguang_skill",
                "run_shiguang_skill_program"
            ]
        );
        assert!(tools[0]["description"]
            .as_str()
            .unwrap()
            .contains("仅在用户明确要求"));
        assert_eq!(tools[1]["inputSchema"]["required"], json!(["name"]));
        assert_eq!(
            tools[2]["inputSchema"]["required"],
            json!(["name", "entry"])
        );
    }

    #[test]
    fn remote_progress_formats_sftp_and_ssh() {
        let sftp = json!({"task":{"kind":"sftp_upload","status":"running","bytes":5242880,"total_bytes":10485760}});
        let (p, total, msg) = format_remote_progress(&sftp, 12);
        assert_eq!(p, 5242880);
        assert_eq!(total, Some(10485760));
        assert!(msg.contains("50.0%"));

        let ssh = json!({"task":{"kind":"ssh_exec","status":"running","bytes":0},"next_offset":2048});
        let (p, total, msg) = format_remote_progress(&ssh, 30);
        assert_eq!(p, 30);
        assert_eq!(total, None);
        assert!(msg.contains("30s"));
        assert!(msg.contains("2048"));
    }

    #[test]
    fn request_id_key_distinguishes_string_and_number() {
        assert_ne!(request_id_key(&json!(1)), request_id_key(&json!("1")));
        assert_eq!(request_id_key(&json!(42)), request_id_key(&json!(42)));
    }

    #[test]
    fn device_tools_definitions_match_predicate() {
        let defs = device_tools::definitions();
        let names: Vec<&str> = defs.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "list_devices",
                "device_list_directory",
                "device_read_text",
                "device_write_text",
                "device_edit_text",
                "device_run_command",
                "device_run_python",
                "device_upload_file",
                "device_download_file",
                "device_recycle_file",
            ]
        );
        for name in &names {
            assert!(device_tools::is_device_tool(name), "missing predicate for {name}");
        }
        assert!(!device_tools::is_device_tool("cloud_relay_revoke"));
        assert!(!device_tools::is_device_tool("list_servers"));
    }

    #[test]
    fn cloud_cli_tool_schema_is_well_formed() {
        let tools = cloud_cli_tools();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool["name"], "run_cloud_cli");
        assert_eq!(
            tool["inputSchema"]["required"],
            json!(["tool_id", "command"])
        );
        assert_eq!(tool["inputSchema"]["additionalProperties"], json!(false));
        assert_eq!(tool["inputSchema"]["properties"]["timeout_secs"]["minimum"], json!(5));
        assert_eq!(tool["inputSchema"]["properties"]["timeout_secs"]["maximum"], json!(180));
    }
}

async fn bridge(payload: Value) -> Result<Value> {
    let dir = std::env::var_os("SHIGUANG_DATA_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::data_dir().map(|p| p.join("com.deskhelper.win")))
        .ok_or_else(|| anyhow!("找不到拾光数据目录"))?;
    let info: Value = serde_json::from_slice(
        &std::fs::read(dir.join("mcp-bridge.json"))
            .map_err(|_| anyhow!("拾光未运行，请先启动桌面应用"))?,
    )?;
    let port = info
        .get("port")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("桥接端口无效"))?;
    let token = info
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("桥接令牌无效"))?;
    let response = bridge_client()
        .post(format!("http://127.0.0.1:{port}/"))
        .header("x-shiguang-token", token)
        .json(&payload)
        .send()
        .await
        .map_err(|e| anyhow!("无法连接拾光，请确认桌面应用正在运行（{e}）"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| anyhow!("读取拾光响应失败（HTTP {status}）：{e}"))?;
    let value: Value = serde_json::from_str(&body).map_err(|_| {
        let head: String = body.chars().take(120).collect();
        anyhow!("拾光返回的不是有效响应（HTTP {status}）：{head}。可能端口被其他程序占用，请重启拾光后重试")
    })?;
    if let Some(e) = value.get("error").and_then(Value::as_str) {
        return Err(anyhow!(e.to_string()));
    }
    Ok(value)
}
