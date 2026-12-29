//! Shared device-relay MCP tool schemas. No desktop dependencies.
use serde_json::{json, Value};

pub fn is_device_tool(name: &str) -> bool {
    matches!(
        name,
        "list_devices"
            | "device_list_directory"
            | "device_read_text"
            | "device_write_text"
            | "device_edit_text"
            | "device_run_command"
            | "device_run_python"
            | "device_upload_file"
            | "device_download_file"
            | "device_recycle_file"
    )
}

pub fn definitions() -> Vec<Value> {
    let device_id = json!({
        "type": "string",
        "description": "目标设备编号（32 位十六进制 id，从 list_devices 获取）"
    });
    let remote_path = json!({
        "type": "string",
        "description": "目标 Windows 设备上的绝对路径（不是本机路径），例如 C:\\Users\\Administrator\\Desktop\\a.txt"
    });

    vec![
        json!({
            "name": "list_devices",
            "description": "列出已接入当前拾光服务端的远程 Windows 设备（返回 id、name、online）。操控设备前先调用本工具确认设备编号和在线状态。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_list_directory",
            "description": "列出远程目标设备的盘符或目录内容（最多返回 500 项）。path 为空字符串或省略时列出所有盘符。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "path": {
                        "type": "string",
                        "description": "目标设备目录绝对路径；空字符串或省略时列出盘符"
                    }
                },
                "required": ["device_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_read_text",
            "description": "读取远程目标设备上的文本文件（自动兼容 UTF-8 / GBK），单次最多 48 KiB；大文件可用 offset 分段续读。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "path": remote_path,
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "可选起始字符偏移，默认 0"
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 49152,
                        "description": "可选最大字符数，默认 48000，上限 49152"
                    }
                },
                "required": ["device_id", "path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_write_text",
            "description": "在远程目标设备创建或覆写文本/代码文件（上限 256 KiB，自动创建父目录）。默认不覆盖已有文件，覆写需显式设 overwrite=true。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "path": remote_path,
                    "text": {
                        "type": "string",
                        "description": "完整文本内容（UTF-8，上限 256 KiB）"
                    },
                    "overwrite": {
                        "type": "boolean",
                        "description": "文件已存在时是否覆盖，默认 false"
                    }
                },
                "required": ["device_id", "path", "text"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_edit_text",
            "description": "精确编辑远程目标设备上已有的文本/代码文件。支持 replace（精确替换 old_text -> new_text）、append（末尾追加）、prepend（开头插入）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "path": remote_path,
                    "mode": {
                        "type": "string",
                        "enum": ["replace", "append", "prepend"],
                        "description": "编辑模式，默认 replace"
                    },
                    "old_text": {
                        "type": "string",
                        "description": "replace 模式待替换原文，需精确匹配"
                    },
                    "new_text": {
                        "type": "string",
                        "description": "replace 模式替换后的文本"
                    },
                    "content": {
                        "type": "string",
                        "description": "append/prepend 模式插入的文本"
                    },
                    "all": {
                        "type": "boolean",
                        "description": "replace 模式是否替换全部匹配，默认 false"
                    }
                },
                "required": ["device_id", "path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_run_command",
            "description": "在远程目标 Windows 设备执行命令（外部程序 argv / cmd / PowerShell），等待完成并返回 stdout/stderr/exit_code，期间自动回报进度并支持取消终止进程树。调用外部程序（git、node、npm、python 等）优先用 argv 避免转义问题；PowerShell 脚本选 shell=powershell（可用 script_args 在脚本中通过 $DHArgs 读取）。单次最长 600 秒。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "argv": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "推荐。外部程序与参数数组，如 [\"git\", \"status\", \"-sb\"]；第一项仅放程序名"
                    },
                    "command": {
                        "type": "string",
                        "description": "cmd 命令或 PowerShell 脚本正文；提供 argv 时忽略"
                    },
                    "shell": {
                        "type": "string",
                        "enum": ["auto", "cmd", "powershell"],
                        "description": "仅 command 使用，默认 auto"
                    },
                    "workdir": {
                        "type": "string",
                        "description": "目标设备工作目录（绝对路径）；默认桌面，含 files 时默认临时目录"
                    },
                    "stdin": {
                        "type": "string",
                        "description": "写入子进程标准输入的 UTF-8 文本"
                    },
                    "environment": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "传给子进程的环境变量"
                    },
                    "files": {
                        "type": "object",
                        "description": "执行前写入工作目录的临时文件映射（键为简单文件名，值为字符串或 JSON）"
                    },
                    "script_args": {
                        "description": "PowerShell 结构化 JSON 参数，脚本中通过 $DHArgs 访问"
                    },
                    "powershell_strict": {
                        "type": "boolean",
                        "description": "PowerShell 严格模式，默认 true"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 600,
                        "description": "超时秒数，默认 60，上限 600"
                    }
                },
                "required": ["device_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_run_python",
            "description": "直接在远程目标 Windows 设备运行 Python 脚本（自动查找 python/python3/py -3，UTF-8 编码，执行后自动清理临时脚本），期间自动回报进度并支持取消。单次最长 600 秒。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "code": {
                        "type": "string",
                        "description": "完整的 Python 脚本源码（UTF-8）"
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选命令行参数（sys.argv[1:]）"
                    },
                    "workdir": {
                        "type": "string",
                        "description": "目标设备工作目录（绝对路径）"
                    },
                    "stdin": {
                        "type": "string",
                        "description": "写入标准输入的 UTF-8 文本"
                    },
                    "environment": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "传给 Python 进程的环境变量"
                    },
                    "files": {
                        "type": "object",
                        "description": "执行前写入工作目录的输入文件映射"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 600,
                        "description": "超时秒数，默认 60，上限 600"
                    }
                },
                "required": ["device_id", "code"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_upload_file",
            "description": "上传本机单个普通文件到远程目标设备（经拾光中转/OSS，支持最大 5 GiB，自动 SHA-256 校验与进度回报）。目标文件已存在时拒绝覆盖（如需覆盖请先将旧文件移入回收站或改名）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "local_path": {
                        "type": "string",
                        "description": "本机源文件绝对路径"
                    },
                    "remote_path": {
                        "type": "string",
                        "description": "目标设备上的完整文件路径（若以 \\ 结尾则自动拼接本机文件名）"
                    }
                },
                "required": ["device_id", "local_path", "remote_path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_download_file",
            "description": "从远程目标设备下载单个普通文件到本机绝对路径（经拾光中转/OSS，支持最大 5 GiB，自动 SHA-256 校验与进度回报）。本机目标文件已存在时拒绝覆盖。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "remote_path": remote_path,
                    "local_path": {
                        "type": "string",
                        "description": "本机保存的完整绝对文件路径（不能已存在）"
                    }
                },
                "required": ["device_id", "remote_path", "local_path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "device_recycle_file",
            "description": "将远程目标设备上指定的单个普通文件移入系统回收站。不支持删除目录或批量删除；删除前须确认符合用户授权范围。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": device_id,
                    "path": remote_path
                },
                "required": ["device_id", "path"],
                "additionalProperties": false
            }
        }),
    ]
}
