//! 内置工具 JSON schema 装配：`builtin_tools()`、`with_description`、
//! `ToolDefinition` contract view 与展示优先级。
use super::{json, ToolDefinition, ToolDefinitionContractView, product_visible_tool_name, canonical_tool_name, tool_kind_for_name, tool_exposure_for_name, tool_display_metadata_for_name, default_permission_facts_for_name, Value, TOOL_TIME_NOW, TOOL_ECHO_INPUT, TOOL_ASK_USER, TOOL_WORKSPACE_READ_FILE, TOOL_WORKSPACE_READ_DOCUMENT, TOOL_WORKSPACE_READ_FILE_SEGMENT, TOOL_WORKSPACE_LIST_FILES, TOOL_WORKSPACE_PATH_INFO, TOOL_WORKSPACE_SEARCH_TEXT, TOOL_WORKSPACE_GLOB_FILES, TOOL_WEB_FETCH_URL, TOOL_WEB_SEARCH_QUERY, TOOL_MCP_RESOURCE_READ, TOOL_TOOL_SEARCH, TOOL_WORKSPACE_WRITE_FILE, TOOL_WORKSPACE_EDIT_FILE, TOOL_WORKSPACE_RUN_COMMAND, TOOL_WORKSPACE_BATCH, TOOL_WORKSPACE_GATHER_CONTEXT, TOOL_PLAN_CONTROL, TOOL_VIEW_IMAGE, TOOL_TODO_WRITE, TOOL_TODO_LIST, TOOL_SPILL_READ, TOOL_CREATE_GOAL, TOOL_GET_GOAL, TOOL_UPDATE_GOAL, TOOL_PRESENT, TOOL_FUZZY_FILE_SEARCH, TOOL_GIT_DIFF_REMOTE, TOOL_JOB_START, TOOL_JOB_OUTPUT, TOOL_JOB_KILL, TOOL_JOB_LIST, TOOL_SKILL_LOAD, TOOL_SUBAGENT, TOOL_SPAWN_TEAMMATE, TOOL_LIST_AGENTS, TOOL_SEND_MESSAGE, TOOL_INTERRUPT_AGENT, TOOL_UPDATE_TEAMMATE_SCOPE, TOOL_DRAIN_INBOX, TOOL_WORKFLOW, TOOL_TEAM_TASK_CREATE, TOOL_TEAM_TASK_UPDATE, TOOL_TEAM_TASK_LIST, TOOL_TEAM_TASK_GET, TOOL_ACP_DELEGATE};

impl ToolDefinition {
    pub fn contract_view(&self) -> ToolDefinitionContractView {
        ToolDefinitionContractView {
            name: product_visible_tool_name(self.name),
            canonical_tool_name: product_visible_tool_name(self.name),
            execution_primitive: canonical_tool_name(self.name)
                .unwrap_or(self.name)
                .to_string(),
            description: self.description.to_string(),
            input_schema: self.input_schema.clone(),
            kind: tool_kind_for_name(self.name).as_str().to_string(),
            exposure: tool_exposure_for_name(self.name).as_str().to_string(),
            display_metadata: tool_display_metadata_for_name(self.name),
            permission_facts: default_permission_facts_for_name(self.name),
        }
    }
}

pub fn with_description(schema: Value) -> Value {
    let desc = json!({
        "type": "string",
        "description": "用中文极简描述本次工具调用的目的，用于用户界面展示。每次调用工具时必须提供此字段。例如「读取 config.json」「搜索 TokenManager」「运行单元测试」。"
    });
    if let Some((root_obj, properties)) = schema.as_object().and_then(|root_obj| {
        root_obj
            .get("properties")
            .and_then(|p| p.as_object())
            .map(|properties| (root_obj, properties))
    }) {
        let mut props = properties.clone();
        props.insert("description".to_string(), desc);
        let mut object = root_obj.clone();
        object.insert("properties".to_string(), Value::Object(props));
        let mut required = object
            .get("required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !required
            .iter()
            .any(|value| value.as_str() == Some("description"))
        {
            required.push(Value::String("description".to_string()));
        }
        object.insert("required".to_string(), Value::Array(required));
        return Value::Object(object);
    }
    schema
}

pub fn builtin_tools() -> Vec<ToolDefinition> {
    let mut tools = vec![
        ToolDefinition {
            name: TOOL_TIME_NOW,
            description: "返回当前本机 UNIX 时间戳，适合最小时间查询演示。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_ECHO_INPUT,
            description: "把传入的 text 原样返回，适合验证 tool roundtrip。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "需要原样回显给用户的文本"
                    }
                },
                "required": ["text"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_ASK_USER,
            description:
                "向用户提问并持久等待其回答，适合需要用户确认、选择或补充信息后才能继续的场景；调用后本轮挂起直至用户作答或取消并返回用户的回答（options 提供可选快捷回答；multiSelect=true 时可多选）。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "要向用户提出的问题"
                    },
                    "options": {
                        "type": "array",
                        "items": {
                            "type": "string"
                        },
                        "description": "可选的预设回答选项，用户可直接点选"
                    },
                    "multiSelect": {
                        "type": "boolean",
                        "description": "仅当问题需要用户同时选择多个选项时置 true；默认 false（单选，选一项即提交）"
                    }
                },
                "required": ["question"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_READ_FILE,
            description: "读取当前工作区内的文本文件内容预览，需要提供相对路径；大文件会被拒绝并引导改用分段读取。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对文件路径"
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_READ_DOCUMENT,
            description: "把当前工作区内的办公文档（Word/PPT/Excel/ODF/RTF/EPUB/CSV/PDF）本地转换为 GitHub 风格 Markdown 文本返回，需要提供相对路径；扫描版 PDF（无内嵌文本）不支持，转换结果超出 maxOutputBytes 时截断并在 truncated 字段给出证据。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对文档路径（.doc/.docx/.ppt/.pptx/.xls/.xlsx/.odt/.ods/.odp/.rtf/.epub/.csv/.pdf 等）"
                    },
                    "maxOutputBytes": {
                        "type": "integer",
                        "description": "转换结果 Markdown 输出上限（字节），默认 524288"
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_READ_FILE_SEGMENT,
            description: "按行读取当前工作区文件的一段内容，适合大文件局部查看。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对文件路径"
                    },
                    "startLine": {
                        "type": "integer",
                        "description": "从第几行开始读取，最小为 1；分页参数以 gather 回显为准"
                    },
                    "lineCount": {
                        "type": "integer",
                        "description": "读取多少行，默认 40，最大 400"
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_LIST_FILES,
            description: "列出当前工作区目录下的文件和子目录，可指定相对路径和返回条数。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对目录路径，默认为 ."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "最多返回多少个条目，默认 40"
                    }
                },
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_PATH_INFO,
            description: "返回工作区内文件或目录的路径元信息，适合快速判断它是什么、大小和层级。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对路径，默认为 ."
                    }
                },
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_SEARCH_TEXT,
            description: "递归搜索工作区目录内的文本内容，返回命中的路径、行号和预览。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "要搜索的关键字或文本片段"
                    },
                    "path": {
                        "type": "string",
                        "description": "搜索起点目录，默认为 ."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "最多返回多少条命中，默认 20"
                    },
                    "ignoreCase": {
                        "type": "boolean",
                        "description": "是否忽略大小写，默认 true"
                    },
                    "regex": {
                        "type": "boolean",
                        "description": "是否按增强模式匹配 query；当前 v1 使用通配符式匹配，默认 false"
                    },
                    "filePattern": {
                        "type": "string",
                        "description": "可选的路径子串过滤，例如 .rs 或 src/agent"
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_GLOB_FILES,
            description: "按路径 pattern 递归匹配工作区内文件，适合大代码库中的文件发现。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "要匹配的路径模式，例如 src/*.rs 或 *tool*"
                    },
                    "path": {
                        "type": "string",
                        "description": "搜索起点目录，默认为 ."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "最多返回多少条路径命中，默认 50"
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WEB_FETCH_URL,
            description: "抓取指定 http/https URL 的正文内容预览，不承担搜索排序职责。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "要抓取的 http/https URL"
                    },
                    "timeoutMs": {
                        "type": "integer",
                        "description": "请求超时毫秒数，默认 15000"
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WEB_SEARCH_QUERY,
            description: "搜索实时网络（live web）并返回最相关的 URL 与 highlights 摘录，用于获取模型训练数据之外的新鲜信息；不把抓取和搜索混为一个工具；每次调用必须同时给出 query 与 objective（本轮搜索目标）。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "外部搜索关键词"
                    },
                    "objective": {
                        "type": "string",
                        "description": "Goal for this search turn; say which documents should rank first, which should be excluded, and what specific facts or figures to pull from them."
                    },
                    "timeoutMs": {
                        "type": "integer",
                        "description": "请求超时毫秒数，默认 15000"
                    }
                },
                "required": ["query", "objective"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            // ── Boundary decision (PA-076 P2-6): MCP resource read stays in the capability
            // registry path (runtime/tool_exec.rs:execute_resource_registry_tool_call). The
            // builtin registry entry is discovery metadata only; actual execution goes through
            // the source-bound `McpTransport` + `CapabilityRegistry`, not the governed
            // dispatcher. Adding a governed handler for this descriptor WOULD create a double
            // execution path, which is explicitly forbidden. ──
            name: TOOL_MCP_RESOURCE_READ,
            description: "通过 capability registry 读取指定 MCP 资源 capability 的只读内容，不混入普通工具执行。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "capabilityId": {
                        "type": "string",
                        "description": "目标 resource capability id，例如 mcp:resource:repo-index"
                    },
                    "arguments": {
                        "type": "object",
                        "description": "传给 resource capability 的结构化参数"
                    }
                },
                "required": ["capabilityId"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            // ── Boundary decision (PA-076 P2-6): ToolSearch stays in the capability registry
            // path (runtime/tool_exec.rs:execute_tool_search_registry_tool_call). The builtin
            // registry entry is discovery metadata only; actual search and elevation go through
            // the `ToolSearchElevator` + `TurnToolView` + `CapabilityRegistry`, not the
            // governed dispatcher. Adding a governed handler WOULD create a double execution
            // path, which is explicitly forbidden. ──
            name: TOOL_TOOL_SEARCH,
            description: "搜索 capability registry 中可用的工具候选，作为 deferred / dynamic tool discovery 入口。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "可选查询词；为空时返回默认候选列表"
                    },
                    "sourceId": {
                        "type": "string",
                        "description": "可选 source id，用于缩小 discovery 范围"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "最多返回多少条候选，默认 8"
                    }
                },
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_WRITE_FILE,
            description: "在当前工作区内新建或整文件覆写文本文件，可控制是否允许覆盖现有文件。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对文件路径"
                    },
                    "content": {
                        "type": "string",
                        "description": "要写入文件的完整文本内容"
                    },
                    "overwrite": {
                        "type": "boolean",
                        "description": "是否允许覆盖已存在文件，默认 true"
                    },
                    "expectedHash": {
                        "type": "string",
                        "description": "可选。CAS 乐观并发守卫：当前文件的预期 SHA-256 哈希值。若磁盘文件哈希不匹配，则拒绝写入并提供自愈指引。"
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_EDIT_FILE,
            description: "在当前工作区内按 oldText/newText 对文本文件做受控替换；默认只允许单一匹配。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对文件路径"
                    },
                    "oldText": {
                        "type": "string",
                        "description": "需要被替换的原始文本"
                    },
                    "newText": {
                        "type": "string",
                        "description": "替换后的新文本"
                    },
                    "replaceAll": {
                        "type": "boolean",
                        "description": "是否允许替换全部匹配，默认 false"
                    },
                    "expectedHash": {
                        "type": "string",
                        "description": "可选。CAS 乐观并发守卫：当前文件的预期 SHA-256 哈希值。若磁盘文件哈希不匹配，则拒绝编辑并提供自愈指引。"
                    }
                },
                "required": ["path", "oldText", "newText"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_RUN_COMMAND,
            description: "在当前工作区内受控执行命令，返回 cwd、timeout、exitCode、stdout 和 stderr。提示：严禁执行 rmdir /s、remove-item 或 rm -rf；清理工作区临时文件时优先使用 git clean 或修改 .gitignore；在 Windows 下避免使用 ';' 复合多条命令，请使用 '&&'。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "要执行的命令文本"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "执行命令时的工作区内相对目录，默认 ."
                    },
                    "timeoutMs": {
                        "type": "integer",
                        "description": "命令超时毫秒数，默认 120000，最大 600000；长任务请改用后台执行 `job_start`（`job_output` 取增量输出、`job_kill` 终止，无超时上限）"
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_BATCH,
            description: "批量执行多个工具子调用，可选并发和 continueOnError，用于一次性收集多个上下文片段。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "parallel": {
                        "type": "boolean",
                        "description": "是否并发执行；当 continueOnError=false 时会自动退回串行"
                    },
                    "continueOnError": {
                        "type": "boolean",
                        "description": "某个子调用失败后是否继续执行其余子调用"
                    },
                    "calls": {
                        "type": "array",
                        "description": "子调用列表，每个元素包含 name 和可选 arguments",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "arguments": { "type": "object" }
                            },
                            "required": ["name"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["calls"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_WORKSPACE_GATHER_CONTEXT,
            description: "围绕一个路径自动收集最合适的上下文：文件会拿 path info 和首段内容，目录会拿 path info 和文件列表，带 query 时会连同搜索结果一起返回。大文件可用 startLine 分页续读。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "目标路径，默认为 ."
                    },
                    "paths": {
                        "type": "array",
                        "description": "可选的多路径聚合输入；提供后会依次对每个路径执行单路径 gather 并汇总结果",
                        "items": {
                            "type": "string"
                        }
                    },
                    "query": {
                        "type": "string",
                        "description": "可选搜索词；提供后会进入搜索模式"
                    },
                    "startLine": {
                        "type": "integer",
                        "description": "从第几行开始读取（最小 1）。显式提供时对所有模式生效，多路径下逐路径生效；未提供时文件模式从第 1 行、搜索模式自动定位命中附近片段。requestedStartLine/startLineFallback 为 output-only 聚合回显，模型不得回填（回填触发 invalid_arguments）"
                    },
                    "lineCount": {
                        "type": "integer",
                        "description": "文件模式下读取多少行，默认 80，最大 400"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "目录模式和搜索模式下的条数限制，默认 40"
                    }
                },
                "additionalProperties": false
            })),
        },
        // ── PA-076 phase 7 P2-6: Plan + ViewImage 追加在既有定义之后，保持稳定前缀（Decision 10）。 ──
        ToolDefinition {
            name: TOOL_PLAN_CONTROL,
            description: "Plan 模式的退出审查入口（模型可见名 ExitPlanMode）：提交完整 Markdown 方案请用户批准，批准后退出 Plan 模式并解锁写/执行。步骤进度一律走 TodoWrite，团队分工走 team_task_*，长程目标走 create_goal。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "plan": {
                        "type": "string",
                        "description": "完整方案正文（Markdown，必须以 '# 标题' 开头）"
                    }
                },
                "required": ["plan"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_VIEW_IMAGE,
            description: "读取工作区内图片并返回规范化 image artifact（受控引用 + magic-byte MIME/尺寸元数据）；默认不嵌入文件字节，是否将字节发送给模型由 provider modality 决定（design Decision 11）。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "当前工作区内的相对图片路径"
                    },
                    "includeBytes": {
                        "type": "boolean",
                        "description": "是否在 artifact 中嵌入字节；默认 false（仅返回受控引用和元数据）"
                    },
                    "maxWidth": {
                        "type": "integer",
                        "description": "最大允许的图片宽度，超出标记 truncated（默认 8192）"
                    },
                    "maxHeight": {
                        "type": "integer",
                        "description": "最大允许的图片高度，超出标记 truncated（默认 8192）"
                    },
                    "maxBytes": {
                        "type": "integer",
                        "description": "嵌入字节时的最大文件字节数，超出标记 truncated（默认 2 MiB）"
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            })),
        },
    ];
    tools.extend(team_agent_tool_definitions());
    tools.extend(team_task_tool_definitions());
    tools.extend([
        ToolDefinition {
            name: TOOL_TODO_WRITE,
            description: "记录并全量覆写**本智能体**的步骤清单（Todo）以规划多步工作并展示进度；单步简单任务可跳过。团队分工用 team_task_*，长程目标用 create_goal，Plan 模式不是任务清单。在开始前为每个具体步骤添加一条 todo；当仍有工作剩余时，将正在执行的任务置为 in_progress（支持并发多个）；某个步骤经物理验证完成后，立即更新置为 completed。参数直接传入全量 todos 列表。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "description": "全量任务列表，替换之前的列表",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {
                                    "type": "string",
                                    "description": "任务内容，简短的祈使句描述"
                                },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed"],
                                    "description": "pending (未开始) | in_progress (进行中) | completed (已完成)"
                                }
                            },
                            "required": ["content", "status"]
                        }
                    },
                    "session_id": {
                        "type": "string",
                        "description": "可选 session id，默认当前 session"
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_TODO_LIST,
            description: "获取当前 session 记录的 Todo 步骤列表及状态（单智能体步骤，非团队看板、非 Plan 模式）。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "可选 session id"
                    }
                },
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_SPILL_READ,
            description: "按 content_ref 回读大输出落盘溢出（spill）的内容，支持 offset/limit 分段读取。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "ref_id": {
                        "type": "string",
                        "description": "spilled 结果里返回的 content_ref（64 位十六进制内容哈希）"
                    },
                    "offset": {
                        "type": "integer",
                        "description": "起始字节偏移，默认 0"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "本次读取的最大字节数，默认 8000，上限 200000"
                    }
                },
                "required": ["ref_id"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_CREATE_GOAL,
            description: "创建会话级持久目标（跨多轮自动续行的顶层验收标准）；它不承载步骤清单——步骤归 TodoWrite。Plan 模式是方案审批，团队分工是 team_task_*。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "objective": {
                        "type": "string",
                        "description": "目标的具体描述与验收要求"
                    },
                    "max_goal_rounds": {
                        "type": "integer",
                        "description": "允许的最大续行轮次上限，默认 50"
                    },
                    "session_id": {
                        "type": "string",
                        "description": "可选 session id，默认当前 session"
                    }
                },
                "required": ["objective"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_GET_GOAL,
            description: "获取当前会话的持久目标信息、当前阶段 phase 与修订号 revision。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "可选 session id"
                    }
                },
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_UPDATE_GOAL,
            description: "使用 CAS 乐观锁机制更新当前会话的持久目标状态（complete, pause, resume, edit, blocked）。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "goal_id": {
                        "type": "string",
                        "description": "目标 ID"
                    },
                    "revision": {
                        "type": "integer",
                        "description": "当前目标版本号，必须与服务端一致"
                    },
                    "action": {
                        "type": "string",
                        "enum": ["complete", "pause", "resume", "edit", "blocked"],
                        "description": "更新动作"
                    },
                    "objective": {
                        "type": "string",
                        "description": "编辑时的全新目标描述"
                    },
                    "blocked_reason": {
                        "type": "string",
                        "description": "阻断时的具体原因说明（action 为 blocked 时必填）"
                    },
                    "max_goal_rounds": {
                        "type": "integer",
                        "description": "编辑时的全新轮次上限"
                    },
                    "session_id": {
                        "type": "string",
                        "description": "可选 session id"
                    }
                },
                "required": ["goal_id", "revision", "action"],
                "additionalProperties": false
            })),
        },
        // W37-C1：Present —— 按引用向用户呈报文件卡片（最多 4 个）。
        ToolDefinition {
            name: TOOL_PRESENT,
            description: "向用户呈报工作区内的文件（最多 4 个，按引用展示卡片，含大小与类型）；适合交付成果、展示截图或文档时使用，不会把文件内容读进上下文。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "files": {
                        "type": "array",
                        "maxItems": 4,
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {
                                    "type": "string",
                                    "description": "工作区内的相对文件路径"
                                },
                                "description": {
                                    "type": "string",
                                    "description": "该文件的一句话说明（可选）"
                                }
                            },
                            "required": ["path"],
                            "additionalProperties": false
                        },
                        "description": "要呈报的文件列表（1–4 项）"
                    }
                },
                "required": ["files"],
                "additionalProperties": false
            })),
        },
        // W37-C1：Find —— 模糊文件名检索。
        ToolDefinition {
            name: TOOL_FUZZY_FILE_SEARCH,
            description: "在工作区内按模糊关键词检索文件路径（大小写不敏感的包含匹配并打分），适合只记得文件名片段时定位文件。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "文件名模糊查询关键词"
                    },
                    "maxResults": {
                        "type": "integer",
                        "description": "返回匹配数量上限（可选，默认 20）"
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            })),
        },
        // W37-C1：GitDiff —— 本地与远端分支的差异。
        ToolDefinition {
            name: TOOL_GIT_DIFF_REMOTE,
            description: "查看当前工作区 git 仓库与远端 upstream 分支的差异（未设置 targetRef 时默认与 @{upstream} 比较），返回 diff 文本与变更文件清单。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "targetRef": {
                        "type": "string",
                        "description": "可选的目标分支或引用（默认远端 upstream）"
                    }
                },
                "additionalProperties": false
            })),
        },
        // W37-C1：JobStart —— 后台长任务启动。
        ToolDefinition {
            name: TOOL_JOB_START,
            description: "在当前工作区后台启动一个长任务进程（如 dev server、watch 构建、长编译/测试），立即返回 jobId。作业结束（含非 0 退出或超时）会自动向主会话上报结算通知（空闲时自动唤醒，运行中在下一跳步边界注入）；不要用 Run(`sleep ...`) 或忙轮询 JobOutput 等待，如需本轮内事件驱动等待请用 list_agents(wait_ms=...)，按需用 JobOutput 续读输出或 JobKill 终止。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "要执行的可执行命令"
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "命令参数列表（可选；若 command 为交互式 shell 如 bash/sh/zsh，必须传入 -c 或脚本路径，不能留空）"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "工作目录（可选，默认当前工作区 root）"
                    },
                    "timeoutMs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "超时上限毫秒数（可选，必须 > 0；省略表示无超时限制）"
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            })),
        },
        // W37-C1：JobOutput —— 读取后台任务输出。
        ToolDefinition {
            name: TOOL_JOB_OUTPUT,
            description: "按 jobId 读取后台任务的累计输出与状态，可选择性等待任务结束（wait+timeoutMs）或从指定 offset 增量读取。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "jobId": {
                        "type": "string",
                        "description": "JobStart 返回的任务 ID"
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "是否阻塞等待任务结束（可选；未传时若传入正数 timeoutMs 则默认阻塞等待，否则默认 false 立即返回）"
                    },
                    "timeoutMs": {
                        "type": "integer",
                        "description": "等待超时毫秒数（可选；隐式等待上限 30000ms，显式 wait=true 上限 300000ms）"
                    },
                    "offset": {
                        "type": "integer",
                        "description": "起始读取游标 offset（可选，默认 0）"
                    }
                },
                "required": ["jobId"],
                "additionalProperties": false
            })),
        },
        // W37-C1：JobKill —— 终止后台任务。
        ToolDefinition {
            name: TOOL_JOB_KILL,
            description: "按 jobId 终止一个仍在运行的后台任务进程。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "jobId": {
                        "type": "string",
                        "description": "JobStart 返回的任务 ID"
                    }
                },
                "required": ["jobId"],
                "additionalProperties": false
            })),
        },
        // W37-C1：JobList —— 列出后台任务。
        ToolDefinition {
            name: TOOL_JOB_LIST,
            description: "列出当前会话全部后台任务（含运行中与历史保留项）及其状态。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            })),
        },
        // W42/PA-149 + P0：SkillLoad —— 技能正文强制加载点（契约矩阵 B2，91 字符）。
        ToolDefinition {
            name: TOOL_SKILL_LOAD,
            description: "按技能名加载已安装技能的 SKILL.md 正文。用户点名技能或任务明显匹配时，必须先调用本工具加载正文，再执行任务动作；不得凭技能清单摘要直接执行。正文已在本轮注入时不得重复加载。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "要加载正文的技能名（与可用技能列表里的名字一致）"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            })),
        },
        acp_delegate_tool_definition(),
    ]);
    tools
}

fn team_agent_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: TOOL_SUBAGENT,
            description: "派生子智能体执行独立或延续性子任务并返回聚合结果。上下文模式三选一（按信息隔离、上下文依赖与任务连续性原则选择）：(1) 默认全新上下文（省略 fork_from 与 resume_subagent_id）：子任务边界清晰、仅凭 prompt 即可独立完成时使用，避免携带无关历史；(2) 分叉上下文（fork_from）：子任务强依赖既有对话进展时传 \"parent\" 继承父会话前缀（同模型可直接复用前缀缓存），或传既有 <subagent_id> 从该子智能体既有进度分支（含故障中断后切换模型接力）；(3) 原地续跑（resume_subagent_id）：需在同一子智能体既有状态与历史上继续跟进时使用。run_in_background=true 时立即返回 subagent_id，结束后自动回传结算通知，可配合 list_agents/interrupt_agent 管理，无需用 sleep 轮询。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "可选子智能体简短名称（如英文人名或角色名，用于界面显示；勿填 UUID）"
                    },
                    "role": {
                        "type": "string",
                        "description": "可选极短任务说明标签，跟随会话语言（中文 2-4 字 / 英文 1-2 词，如 调研、检索、审计、测试），用于界面卡片标签展示"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "传递给子智能体的具体任务描述"
                    },
                    "description": {
                        "type": "string",
                        "description": "本次子任务简述，用于跟踪与显示"
                    },
                    "run_in_background": { "type": "boolean", "description": "是否在后台执行" },
                    "fork_from": { "type": "string", "description": "可选：分叉既有会话前缀创建新子智能体。传 \"parent\" 从当前父会话分叉（同模型可复用前缀缓存），或传既有 <subagent_id> 从其既有进度分叉（含异常中断后切换模型接力）。与 resume_subagent_id 互斥。" },
                    "resume_subagent_id": { "type": "string", "description": "可选：原地续跑某个既有子智能体会话，沿用其完整历史与状态。与 fork_from / fork_context 互斥。" },
                    "fork_context": { "type": "boolean", "description": "兼容别名：true 等价于 fork_from=\"parent\"；新调用优先使用 fork_from。" },
                    "timeout": { "type": "string", "description": "可选人类可读时间预算（支持 s/m/h/d 及组合，如 \"5m\"、\"30m\"、\"1h30m\"、\"1d\"，上限 30d）；子智能体自动受父会话剩余时间约束，不能超过父截止线。与正数 timeout_ms 互斥。" },
                    "timeout_ms": { "type": "integer", "description": "可选壁钟超时（毫秒，向后兼容；新调用优先使用人类可读的 timeout）。省略或传 0 表示不设单独壁钟硬超时（仍继承父会话剩余时间预算）；传入正整数时达到上限即以 subagent_timeout 取消。" },
                    "write_scopes": { "type": "array", "items": { "type": "string" }, "description": "可选工作区相对写域白名单（支持目录前缀或结尾 /**，其他通配符将拒绝；省略则继承父工作区全写权限，空数组 [] 表示严格只读并禁止 Run/job_start）。文件写入实时硬拦截；共享工作区下终端命令写入仅触发后置告警，需要强隔离请启用 use_worktree" },
                    "allowed_tools": { "type": "array", "items": { "type": "string" }, "description": "可选工具白名单（支持规范名或模型可见名）；省略则沿用子智能体默认裁剪工具面" },
                    "use_worktree": { "type": "boolean", "description": "可选：是否为写型子智能体创建独立 Git Worktree 隔离工作目录（便于并行编译/测试与 Lead 审查合入）" },
                    "model": { "type": "string", "description": "可选目标模型名称（来自智选池 Smart Route，支持 model 或 provider/model）" },
                    "tier": { "type": "string", "enum": ["workhorse", "flagship"], "description": "可选模型等级：workhorse（主力，默认：探索/检索/编码/测试/重构等日常子任务）| flagship（旗舰，配额稀缺：仅用于复杂架构规划/深度评审/疑难诊断或 workhorse 失败后升级接力）。已配置智选池且非 fork 续跑时省略默认优先路由至 workhorse（无可用 workhorse 时回落宿主/全局默认）" },
                    "required_capabilities": { "type": "array", "items": { "type": "string" }, "description": "可选必需能力标签（如 image_input/img, video_input/vid, audio_input/aud, reasoning/reason, tools）；不满足时严格失败拒绝" },
                    "reasoning_effort": { "type": "string", "enum": ["low", "medium", "high", "max"], "description": "可选思考强度（仅对支持推理的模型生效，非推理模型自动忽略）：low（探索/检索/摘要）| medium（常规编码/测试/重构，推荐）| high（复杂根因诊断/深度评审）| max（极难问题兜底）" },
                    "preset": { "type": "string", "description": "可选预设子智能体 ID（来自 subagent-presets.json）；命中后自动应用其职责提示词、工具/技能限制、写域与默认路由，与 fork_from 互斥" },
                    "external_agent": { "type": "string", "description": "可选外部 ACP agent ID（如 opencode、gemini、cursor、deepseek-harness、claude-acp、codex-acp、antigravity 或自定义 ID）；传入时由外部 ACP agent 执行该子任务，与 provider_id/model_id/model/tier 互斥" }
                },
                "required": ["prompt", "description"],
                "additionalProperties": false
            })),
        },
        workflow_tool_definition(),
        ToolDefinition {
            name: TOOL_SPAWN_TEAMMATE,
            description: "在当前 Agent Team 中派生具有独立角色和职责的持久化队友智能体。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "队友名称（唯一标识）：使用简短、首字母大写、不重名的英文人名（自由选取，勿固定照搬；不得为保留名 lead）"
                    },
                    "role": {
                        "type": "string",
                        "description": "队友简短分工标签，跟随会话语言（中文 2-4 字 / 英文 1-2 词），优先体现模块或任务切片（如 协议、存储、测试、审计、调研）；请显式填写，勿留空"
                    },
                    "description": {
                        "type": "string",
                        "description": "队友职责描述"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "队友系统角色提示词与初始任务"
                    },
                    "context": { "type": "string", "description": "fresh 或 fork，默认 fresh" },
                    "timeout": { "type": "string", "description": "可选人类可读时间预算（支持 s/m/h/d 及组合，如 \"15m\"、\"2h\"、\"1d\"，上限 30d）；队友自动受父会话剩余时间约束，不能超过父截止线。" },
                    "write_scopes": { "type": "array", "items": { "type": "string" }, "description": "可选工作区相对写域白名单（支持目录前缀或结尾 /**，其他通配符将拒绝；省略则继承父工作区全写权限，空数组 [] 表示严格只读并禁止 Run/job_start）。文件写入实时硬拦截；共享工作区下终端命令写入仅触发后置告警，需要强隔离请启用 use_worktree" },
                    "allowed_tools": { "type": "array", "items": { "type": "string" }, "description": "可选工具白名单（支持规范名或模型可见名）；省略则沿用队友默认裁剪工具面" },
                    "use_worktree": { "type": "boolean", "description": "可选：为写型队友创建独立 Git Worktree 隔离工作目录（并行编译/测试互不干扰，改动留在 worktree 内待审查合入）。同一队友跨轮复用同一目录；省略或 false 表示共享工作区" },
                    "model": { "type": "string", "description": "可选目标模型名称（来自智选池 Smart Route，支持 model 或 provider/model）" },
                    "tier": { "type": "string", "enum": ["workhorse", "flagship"], "description": "可选模型等级：workhorse（主力，默认：所有并行队友的编码/测试/调研/执行任务）| flagship（旗舰，配额稀缺：禁止批量分配给并行队友，仅限单点架构评审或疑难升级）。已配置智选池且为 fresh 上下文时省略默认优先路由至 workhorse（无可用 workhorse 时回落宿主/全局默认）" },
                    "required_capabilities": { "type": "array", "items": { "type": "string" }, "description": "可选必需能力标签（如 image_input/img, video_input/vid, audio_input/aud, reasoning/reason, tools）；不满足时严格失败拒绝" },
                    "reasoning_effort": { "type": "string", "enum": ["low", "medium", "high", "max"], "description": "可选思考强度（仅对支持推理的模型生效，非推理模型自动忽略）：low（探索/检索/摘要）| medium（常规编码/测试/重构，推荐）| high（复杂根因诊断/深度评审）| max（极难问题兜底）。并行队友常规任务优先 low 或 medium" },
                    "preset": { "type": "string", "description": "可选预设子智能体 ID（来自 subagent-presets.json）；命中后自动应用其职责提示词、工具/技能限制、写域与默认路由，与 context=fork 互斥" },
                    "external_agent": { "type": "string", "description": "可选外部 ACP agent ID（如 opencode、gemini、cursor、deepseek-harness、claude-acp、codex-acp、antigravity 或自定义 ID）；传入时该队友由外部 ACP agent 驱动（Host-Driven 模式，支持 send_message 续接与 interrupt_agent 取消），与 provider_id/model_id/model/tier 互斥" }
                },
                "required": ["name", "description", "prompt"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_LIST_AGENTS,
            description: "列出团队花名册与当前会话的子智能体运行记录及状态。可选 wait_ms：先等待下一次团队、运行中子智能体或后台作业边沿（成员状态 / 消息 / 任务 / 子智能体或后台作业结算）再列举；若已有未消费结算通知或无任何活跃成员/子智能体/后台作业则立即返回。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "wait_ms": {
                        "type": "integer",
                        "description": "可选等待毫秒数（10000-3600000）。省略则立即列举；给出时按团队或运行中子智能体边沿等待，超时后照常列举。"
                    }
                },
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_SEND_MESSAGE,
            description: "向团队内目标智能体发送协同消息，支持普通排队 (queue) 或紧急插队 (steer)。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "目标智能体名称或标识"
                    },
                    "message": {
                        "type": "string",
                        "description": "要投递的消息文本"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["queue", "steer"],
                        "description": "消息投递模式，默认为 queue"
                    }
                },
                "required": ["target", "message"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_INTERRUPT_AGENT,
            description: "中断指定队友或运行中的子智能体（target 可为队友名称或 subagent_id）。对队友会在下一次收件箱 drain 边界前停止并保留收件箱；对 subagent-* 会立即触发取消令牌中止执行。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "目标智能体名称或 subagent_id"
                    },
                    "reason": {
                        "type": "string",
                        "description": "中断原因说明"
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_UPDATE_TEAMMATE_SCOPE,
            description: "仅限 Team Lead 调用：动态更新已派生队友的 write_scopes 与/或 allowed_tools（下一次驱动该队友时立即生效，不重建会话）。省略字段表示保持不变；注意两字段空数组 [] 语义不同：write_scopes=[] 表示严格只读（禁止任何文件写），allowed_tools=[] 表示清除工具白名单限制（恢复队友默认可用工具集）。非法 write_scopes 会 fail-fast 拒绝且不改动既有状态。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "目标队友名称或 target"
                    },
                    "write_scopes": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "新的工作区写域白名单（仓内相对路径，支持尾部 /**）；省略保持不变，[] 清空为严格只读"
                    },
                    "allowed_tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "新的工具白名单；省略保持不变，[] 表示清除工具白名单限制（恢复队友默认可用工具集，而非禁止所有工具）"
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_DRAIN_INBOX,
            description: "读取并消费调用者自己信箱中的所有待处理消息队列（target 必须等于调用者自身；队友信箱由驱动循环消费，跨成员 drain 会被拒绝）。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "目标智能体名称"
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            })),
        },
    ]
}

fn workflow_tool_definition() -> ToolDefinition {
    let step_item_schema = json!({
        "type": "object",
        "properties": {
            "id": { "type": "string" },
            "action": { "type": "string" },
            "depends_on": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": ["id", "action"]
    });
    ToolDefinition {
        name: TOOL_WORKFLOW,
        description: "根据定义的步骤依赖图（DAG）编排执行多步骤工作流。",
        input_schema: with_description(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "工作流名称"
                },
                "steps": {
                    "type": "array",
                    "description": "工作流步骤列表",
                    "items": step_item_schema
                }
            },
            "required": ["name", "steps"],
            "additionalProperties": false
        })),
    }
}

fn team_task_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: TOOL_TEAM_TASK_CREATE,
            description: "在团队共享看板上创建待认领任务（多智能体分工，含写域与依赖阻塞）；单智能体自己的步骤用 TodoWrite，不要用看板。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "subject": {
                        "type": "string",
                        "description": "任务简明标题"
                    },
                    "description": {
                        "type": "string",
                        "description": "任务详细内容与验收标准"
                    },
                    "write_scopes": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "该任务预期的写操作作用域。**仅协调元数据（advisory）**：不拦截任何写入，也不参与 claim 校验；重叠只会在响应里产生告警。要真正强制写边界，请在 spawn_teammate / subagent 上传 write_scopes"
                    },
                    "blocked_by": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "依赖的前序任务 ID 列表"
                    }
                },
                "required": ["subject", "description"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_TEAM_TASK_UPDATE,
            description: "通过 CAS 乐观锁推进或更新团队看板上的任务状态（认领/完成/释放/删除）。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "目标任务 ID"
                    },
                    "expected_revision": {
                        "type": "integer",
                        "description": "期望的 CAS 版本号，防并发冲突"
                    },
                    "action": {
                        "type": "string",
                        "enum": ["claim", "complete", "release", "delete", "reopen", "reassign"],
                        "description": "要执行的流转操作。reopen（已完成→待认领）与 reassign（改派进行中任务）仅 Team Lead 可用"
                    },
                    "owner": {
                        "type": "string",
                        "description": "认领人名称（action 为 claim 时使用）；action 为 reassign 时为改派目标成员名（必填）"
                    }
                },
                "required": ["task_id", "expected_revision", "action"],
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_TEAM_TASK_LIST,
            description: "列出团队共享看板上所有的任务项、归属人、写域及流转状态。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            })),
        },
        ToolDefinition {
            name: TOOL_TEAM_TASK_GET,
            description: "按 ID 读取团队看板上单个任务的完整内容（含 description / write_scopes / blocked_by）。批量读用 team_task_list；本工具用于确认某条任务的最新 revision 与依赖，避免把整块看板拉进上下文。已删除或不属于本会话的任务按「不存在」拒绝。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "目标任务 ID"
                    }
                },
                "required": ["task_id"],
                "additionalProperties": false
            })),
        },
    ]
}

/// B150/P1：`acp_delegate` 的定义体（从 `builtin_tools()` 抽出，避免该函数越过文件规模门）。
fn acp_delegate_tool_definition() -> ToolDefinition {
    // B150/P1：AcpDelegate —— 把一段任务委派给外部 ACP agent（opencode / antigravity）。
    ToolDefinition {
            name: TOOL_ACP_DELEGATE,
            // B183：显式列出可用 builtin agent id（模型据此直接选 `agent` 参数，不必猜）。
            // C0.5：结果契约必须对模型可见 —— 成功轮与截断轮都回传 `finalText`（外部 agent 最终
            // 正文，超 32000 字符只保留前缀），空正文时 summary 明示未返回文本；仅拒绝/取消/错误
            // 不产 `finalText`，须按 `error.code` 处置。
            description: "把一段任务委派给外部 ACP agent 执行，返回该 agent 的最终结果：成功轮与截断轮（stopReason=`max_tokens`/`max_turn_requests`）都回传 `finalText`（外部 agent 最终正文，超过 32000 字符只保留前缀并置 `finalTextTruncated=true`；截断轮另带 `truncated=true`），并含可选 `usage`（used/size/cost）、`externalSessionId` 与可选 `worktreePath`；无正文时 `finalText` 为空串且 summary 明示未返回文本。仅拒绝/取消/错误不返回 `finalText`，须按 `error.code` 处置。可用 agent id：`opencode`、`antigravity`、`gemini`、`cursor`、`deepseek-harness`、`claude-acp`、`codex-acp`（内置）；自定义 agent 见 `pony acp --list`。",
            input_schema: with_description(json!({
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "description": "ACP agent id：`opencode`、`antigravity`、`gemini`、`cursor`、`deepseek-harness`、`claude-acp`、`codex-acp`（内置）；自定义 agent 见 `pony acp --list`"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "交给外部 agent 的任务描述"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "工作目录（绝对路径；缺省使用当前会话 workspace root）"
                    },
                    "timeoutMs": {
                        "type": "integer",
                        "description": "整轮委派超时毫秒数（缺省由执行策略决定）"
                    },
                    "resumeSessionId": {
                        "type": "string",
                        "description": "可选：要恢复的既有外部 ACP 会话 ID（通过 session/load 续接上下文）"
                    },
                    "useWorktree": {
                        "type": "boolean",
                        "description": "可选：是否为本次委派创建独立 Git Worktree 隔离目录执行并返回 worktreePath"
                    },
                    "additionalDirectories": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选：向外部 ACP agent 额外暴露的绝对目录路径列表（禁止 glob）"
                    }
                },
                "required": ["agent", "prompt"],
                "additionalProperties": false
            })),
    }
}

#[expect(clippy::match_same_arms, reason = "显式分列不同语义分支以保持模式匹配可读性与穷尽性")]
pub fn contract_priority(view: &ToolDefinitionContractView) -> u8 {
    match view.execution_primitive.as_str() {
        TOOL_TIME_NOW => 10,
        TOOL_ECHO_INPUT => 100,
        // PA-114: `ask_user` must outrank the legacy `echo_input` placeholder for the shared
        // product name `Ask`, so the model surface winner switches to ask_user and echo_input
        // drops to Internal exposure (winner logic in `from_builtin_definitions`).
        TOOL_ASK_USER => 110,
        TOOL_WORKSPACE_LIST_FILES => 100,
        TOOL_WORKSPACE_SEARCH_TEXT => 100,
        TOOL_WORKSPACE_GLOB_FILES => 100,
        TOOL_WEB_FETCH_URL => 100,
        TOOL_WEB_SEARCH_QUERY => 100,
        TOOL_MCP_RESOURCE_READ => 100,
        TOOL_TOOL_SEARCH => 100,
        TOOL_WORKSPACE_WRITE_FILE => 100,
        TOOL_WORKSPACE_EDIT_FILE => 100,
        TOOL_WORKSPACE_RUN_COMMAND => 100,
        TOOL_WORKSPACE_BATCH => 100,
        TOOL_WORKSPACE_GATHER_CONTEXT => 100,
        TOOL_WORKSPACE_READ_FILE => 40,
        TOOL_WORKSPACE_READ_FILE_SEGMENT => 30,
        TOOL_WORKSPACE_PATH_INFO => 20,
        TOOL_PLAN_CONTROL => 50,
        TOOL_VIEW_IMAGE => 50,
        // W37-C1：七项新 primitive 与内置工具同级。
        TOOL_PRESENT => 100,
        TOOL_FUZZY_FILE_SEARCH => 100,
        TOOL_GIT_DIFF_REMOTE => 100,
        TOOL_JOB_START => 100,
        TOOL_JOB_OUTPUT => 100,
        TOOL_JOB_KILL => 100,
        TOOL_JOB_LIST => 100,
        // W42/PA-149：技能正文加载与内置只读工具同级。
        TOOL_SKILL_LOAD => 100,
        // B150/P1：ACP 委派与子代理同级的复合工具。
        TOOL_ACP_DELEGATE => 100,
        _ => 50,
    }
}
