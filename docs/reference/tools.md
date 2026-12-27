# 工具参考

> 适用版本：`v1.0.0-rc.2`（`mink-core` `1.0.0-rc.2`）

Mink 内置工具的参数 schema、执行语义、输出保护与资源协议。

| 类别 | 工具 | 说明 |
|------|------|------|
| 文件读写与编辑 | `Read`、`Write`、`Edit` | 本地/VFS 文件、资源 URI 读取、多模态读图与锚定编辑 |
| 搜索与联网 | `Glob`、`Grep`、`WebSearch`、`WebFetch` | 内置 ripgrep 引擎文件/内容检索与独立联网检索 |
| 命令与代码执行 | `Bash`、`Python`、`PythonSandbox`、`RunCode` | 宿主命令/Python、WASI 沙箱与 Python PTC 编排 |
| 任务、计划与目标 | `TodoRead`、`TodoWrite`、`TodoAdvance`、`PlanDraft`、`PlanConfirm`、`PlanClear`、`GoalRead`、`GoalDraft`、`GoalReview` | 持久化任务列表、计划状态机与跨轮目标契约 |
| 委派与视图 | `SubAgent`、`SelectProjection` | 独立/Fork 子代理与只读选择投影 |

## `Read`

读取本地文件、虚拟文件（VFS）、图片或内置资源 URI。

| 参数 | 类型 | 说明 |
|------|------|------|
| `path` | string | 文件路径或资源 URL |

- **行范围与原始模式**：通过路径后缀指定范围，支持 `file:10-20`、`file:10+5`、`file:raw`、`file:raw:10-20`（不接受独立行号参数）。
- **Hashline 与 Replace 输出**：`hashline` 模式下，本地非 raw 读取输出带内容指纹的 snapshot header 与行号：

```text
[src/foo.rs#0A3B]
41:fn target() {
42:    ...
```

  `:raw` 禁用 header 与行号，且不生成 snapshot、不推进 seen-lines（Hashline `Edit` 仍需先有一次非 raw 可编辑 `Read`）。`replace` 模式输出普通行号，不生成 tag。资源 URI 与 VFS 读取始终只读且不生成 tag；VFS 模式下保留 selector 与 `:raw` 语义。
- **内置资源协议**：
  - `artifact://<id>`：读取被截断的工具完整输出，支持行 selector，恢复与 fork 后引用稳定。
  - `skill://list`、`skill://list/all`（别名 `skill://all`）、`skill://<name>`、`skill://<name>/<relative-path>`：从当前 capability snapshot 读取可用 skills 及文件系统 skill 子资源（built-in/runtime skill 仅支持正文；selected skill 直接进入 prompt）。
  - `rule://list`、`rule://<name>`：读取可用 rules。
  - `session://current` 及 `/turns`、`/stats`、`/messages`、`/history`、`/artifacts`：读取当前会话状态；`/turns` 为过滤内部轮次与工具输出的干净逐轮投影，`/history` 为原始 transcript。
- **大文件与 Read Memo**：超过工具结果上限的大文件返回头尾预览、行数与 selector 示例。会话内重复读取未变更的本地文件返回 `"unchanged, no edits since. Reuse that content."` 短响应；`Write`/`Edit` 成功后自动失效，上下文压缩后强制重读。搜索具体内容应先用 `Grep` 定位，再用 `Read` selector 读取目标范围。UI 展示附加 `Read(path) [lines, bytes]` 摘要。
- **多模态读图**：开启图片能力时，`Read` 本地图片（PNG/JPEG/GIF/WebP，magic 嗅探）或 `image://sha256:<hex64>` 会捕获图片并附加到下一次 LLM 请求，返回文本摘要 `Image: WxH MIME (bytes) — path` 与 `[The image will be attached to the next model request.]`。图片不支持行 selector / `:raw`，不写入 `artifacts/`；默认限额 600 张/批、16 MiB 单批与单图、16384px 边长、1600 万像素（可在 `[provider.image]` 覆盖）。已消费图片在下一次请求后投影为 `[Previously attached image: ...]`，重看可幂等调用 `Read image://sha256:<hex64>`。图片能力关闭时走普通文本路径，`image://` 保持未知 scheme fail-closed。TUI 的 `Ctrl+V` 粘贴（见[会话、计划与多模态](../guides/collaboration.md#macos-剪贴板粘贴tui-ctrlv)）仅将剪贴板暂存为绝对路径，捕获仍经 `Read` 完成。

## `Write`

覆盖写入完整文件内容。

| 参数 | 类型 | 说明 |
|------|------|------|
| `path` | string | 文件路径 |
| `content` | string | 完整文件内容 |

- 自动创建缺失父目录，默认写入上限 `FILE_WRITE_MAX_BYTES = 1048576`（1 MiB）。
- 语义为整文件覆盖而非追加；UI 展示附加 `Write(path) [lines, bytes]` 摘要。

## `Edit`

编辑已有文件。runtime 启动时由 `edit_mode` 固定为一种协议，同一次模型请求仅暴露所选模式的 schema 与提示词（`path + patch`、`@PATH#TAG` 与 `old_string`/`new_string` 均无效）。

### Hashline（默认）

唯一参数为 `input`：

```json
{"input":"[src/foo.rs#0A3B]\nPUT 41:\n+    return new_value;\nPUT >55:\n+println!(\"done\");"}
```

- **块与指令**：section header 为 `[PATH#TAG]`，支持带引号路径与单次调用编辑多个文件。支持 `PUT N.=M:`（及 `PUT N:`、`PUT N-M:`）、`PUT <N:`、`PUT >N:`、`PUT <1:`、`PUT >$:`、`CUT N.=M [@register]`、`PUT <N|>N|<1|>$ [@register]`、`PUT N.=M @register`、`REM` 与 `MV DEST`。正文每行以 `+` 开头，坐标始终锚定 snapshot 原始行，不因前序操作位移。
- **行文本锚点**：范围端点支持单/双引号包裹的行文本锚点，如 `PUT 'start line text'..'end line text':` 或 `CUT 'start'..'end':`。按 trim 后精确唯一匹配文件行（`*` 等符号按字面解析），0 匹配或多匹配均 fail-closed 并返回诊断。
- **寄存器与快照**：匿名 `CUT` 仅限本次 `Edit` 内使用；命名寄存器（如 `@saved`）持久化在 session runtime，可跨 section、跨文件、跨调用复用。snapshot 保存规范化全文与 seen-lines（同内容复用版本），上限 30 路径、每路径 4 版本、全局 64 MiB。
- **漂移恢复与 seen-lines**：文件发生无关漂移时，仅当所有锚点可唯一映射且偏移一致才自动恢复；目标改动、删除、拆分、上下文重复或偏移不一致均 fail-closed（仅 HEAD/TAIL 操作允许在 stale 内容上应用并返回 warning）。`edit_enforce_seen_lines=true` 时仅允许锚定 `Read`/`Grep` 完整展示过的行；有限错误回显会授权同 tag 直接重试，超长/超宽回显不授予权限。
- **防空转与多文件语义**：相同输入连续三次 no-op 时第三次升级为失败。多文件先全量预检再顺序提交，中途失败时报告已提交、失败与未提交列表（不宣称跨文件原子性）。不支持上游 `N*` Block locator，也不引入 tree-sitter block resolver。

### Replace

```json
{
  "path": "src/foo.rs",
  "edits": [{"old_text": "old()", "new_text": "new()", "all": false}]
}
```

- `old_text` 不可为空；默认要求唯一匹配（歧义时返回候选行与预览），`all: true` 替换全部。`edits` 顺序生效，后续失败不回滚已提交项。
- 先做精确匹配；未命中且 `edit_fuzzy_match` 开启时，对等行数窗口做空白/兼容标点归一化、相对缩进建模与字符相似度评分（`edit_fuzzy_threshold` 默认 `0.95`），按 dominant-candidate 规则选唯一命中并自动转换缩进；多高置信候选始终拒绝并返回相似度与差异诊断。
- 不创建不存在的文件，仅支持唯一 workspace suffix 路径恢复，保留 BOM、CRLF/LF 与末尾换行。

## `Glob`

按 glob 模式快速枚举文件路径，不读取文件内容。

| 参数 | 类型 | 说明 |
|------|------|------|
| `pattern` | string | glob 模式（遵循 `rg -g` override 语义） |
| `path` | string | 搜索目录，可选，默认当前 `cwd` |

- 本地后端基于 ripgrep `ignore::WalkBuilder` 与 `OverrideBuilder`，不依赖外部 `rg` 二进制；VFS 模式下 `path` 为虚拟根路径，不与宿主 `cwd` 拼接，且仍在调用前校验 pattern。
- 裸文件名递归匹配（如 `*.rs`），含路径分隔符按相对路径匹配（如 `src/*.rs` 仅当前层、`src/**/*.rs` 含子层），`!pattern` 表示排除，无匹配返回空输出。
- 最多遍历 `max_search_files`（默认 5000，可经 `[tools]` 或 `MAX_SEARCH_FILES` 调整）；输出超 100 KB 先截断，最终仍受 `tool_result_max_bytes` 与 `artifact://` 保护。达上限或跳过不可读路径时在末尾附加诊断行。

## `Grep`

基于正则表达式搜索文件、目录或已注册资源 URI 的内容。

| 参数 | 类型 | 说明 |
|------|------|------|
| `pattern` | string | 正则表达式（忽略大小写使用 `(?i)`；不支持 `-i` 或 `output_mode`） |
| `path` | string | 文件、目录或已注册资源 URL（如 `session://current/history`），可选 |
| `glob` | string | 本地/VFS 文件过滤（`rg -g` 语义），可选；资源 URI 不接受 selector 或 glob |
| `context` | integer | 匹配前后上下文行数，可选 |
| `head_limit` | integer | 返回匹配数上限（≥1，受配置上限约束），可选 |

- 本地后端内置 ripgrep（`ignore` / `grep-regex` / `grep-searcher` / `grep-printer`），输出对齐 `rg -n/-C -g`（匹配行 `path:line:content`，上下文行 `path-line-content`，块间 `--`）。Hashline 模式下可直接利用返回中的 `[PATH#TAG]` 与展示行发起 `Edit`。
- 默认上限：`max_search_files = 5000`、`max_search_results = 1000`、搜索内部输出 100 KB（超出后由 `tool_result_max_bytes` 落盘 `artifact://`）。常见截断提示：`scanned first N files`（文件上限）、`truncated at N results`（结果上限）、`output > 100000 bytes`（内部字节上限）、`[Full output: artifact://...]`（统一输出落盘）。

## `WebSearch` 与 `WebFetch`

两个只读联网工具由[端点开关与独立检索凭据](configuration.md#网页搜索与读取)共同启用，受工具白名单与审批控制，向 `[web.retrieval]` 配置的服务发送 DeepSeek 兼容请求（参见 [DeepSeek 网页搜索与抓取](https://api-docs.deepseek.com/zh-cn/guides/search/)）。输出走统一字节预算与 Artifact 保护，中断即时取消本地等待。

| 工具 | 参数 | 结果 |
|------|------|------|
| `WebSearch` | `query`（1–128 Unicode 字符且含非空白）、可选 `count`（1–50，默认 10） | 标题、链接、摘要及可用站点/发布日期；零命中返回空数组 |
| `WebFetch` | `url`（含主机且无凭据的 HTTP(S) URL，≤8192 字符） | 标题、请求链接与网页 Markdown 正文 |

## `Bash`

在当前会话 `cwd` 下通过 `bash -lc` 执行 shell 命令。

| 参数 | 类型 | 说明 |
|------|------|------|
| `command` | string | shell 命令 |
| `timeout` | integer | 单条命令超时秒数，可选 |

- **安全拦截与软提示**：拒绝空命令与危险命令；`rm -rf` 类删除经受限 POSIX 词法解析与 symlink 感知真实路径解析，拒绝 `/`、`/*` 及临时目录（`/tmp`、`/var/folders` 等）之外的真实目标，并保守拦截含变量/命令替换/花括号/重定向/未闭合引号等不可静态判定的目标。用 Bash 读文件、搜索内容或列路径时照常执行，并在尾部附加软提示 `Hint: prefer <Provider> for <purpose>.`。当 `Write`/`Edit` 在工具面中时，系统提示词要求文件写改优先使用专用工具。恢复首步守卫生效时，首个 Bash 调用须额外满足 `FocusedVerificationExec`。
- **超时、中断与分类**：显式 `timeout` 在 `1..=tool_timeout_max` 内按原值执行，超过 `tool_timeout_max`（默认 7200s，最低 5s）直接报错，`0` 回退全局 `tool_timeout`（未设时默认夹在 `5..=tool_timeout_max`）。stdout 与 stderr 合并返回，非零退出附加提示。Ctrl+C/interrupt 中断子进程并标 `command interrupted`（退出码 130 语义，与命令自行 `exit 130` 区分）。失败分类严格基于进程监督事实（`Timeout` / `Interrupted` / `ProcessFailed`），不受输出文本关键词影响。

## `Python`

在宿主环境通过 `python3 -B -W ignore -c` 执行 Python 脚本，可使用完整本地 Python 生态（网络、子进程、C 扩展）。需要隔离时改用 `PythonSandbox`。

| 参数 | 类型 | 说明 |
|------|------|------|
| `script` | string | 内联 Python 代码（与 `script_file` 二选一） |
| `script_file` | string | Python 文件路径（与 `script` 二选一） |
| `timeout` | integer | 超时秒数，可选 |

- 必须使用 `script` 或 `script_file`（传 `code`/`command` 报错）。超时范围、中断语义与进程监督失败分类与 `Bash` 一致。

## `PythonSandbox`

基于 wasmtime + CPython WASI 提供进程级隔离的 Python 执行环境。仅配置的目录可读写，无子进程、无网络、无 C 扩展，具备完整 CPython 标准库。默认构建不包含 `python-sandbox` feature；需显式编译启用并在 `enabled_tools` 中列出才会进入工具面。

| 参数 | 类型 | 说明 |
|------|------|------|
| `script` | string | 内联 Python 代码（与 `script_file` 二选一） |
| `script_file` | string | Python 文件路径（与 `script` 二选一） |
| `timeout` | integer | 超时秒数，可选，范围 `1..=300`（超 300 报错，`0` 回退 `[sandbox_python].timeout`，默认 30 且钳制在 5–300） |

- **路径规则**：运行时注入 `os.chdir`，相对路径与配置目录内的绝对路径均可直接使用：

```python
open("./output/f.txt", "w")
open("/absolute/path/to/project/output/f.txt", "w")
```

- **获取 `python.wasm`**（CPython 3.13+ WASI 构建）：

```bash
curl -sL "https://github.com/brettcannon/cpython-wasi-build/releases/download/v3.13.13/python-3.13.13-wasi_sdk-24.zip" -o python-wasi.zip
unzip python-wasi.zip -d cpython-wasi
```

目录结构包含 `python.wasm`（约 29 MB）、`lib/python3.13/` 标准库与 `LICENSE`。

## `RunCode`（Python PTC）

通过支持顶层 `await` 的 Python 3 程序在代码内编排运行时工具，由 `PtcMode` 控制：

- `off`（默认）：隐藏 `RunCode` 与 `<ptc-sdk>`，行为与未启用 PTC 完全一致。
- `tool`（别名 `hybrid`，推荐）：`RunCode` 与常规工具共存于 wire `tools`，`<ptc-sdk>` 仅补充调用规范、返回类型与仅限 SDK 的工具，不重复输出 wire schema。
- `exclusive`：wire `tools` 仅保留 `RunCode` 与直调控制工具（`TodoRead`/`TodoWrite`/`TodoAdvance`/`PlanDraft`/`PlanConfirm`/`PlanClear`/`GoalRead`/`GoalDraft`/`GoalReview`/`SubAgent`），数据/文件/搜索/命令工具迁入 `<ptc-sdk>`，在 `RunCode` 内通过 `await tools.<Name>(...)` 调度。

| 参数 | 类型 | 说明 |
|------|------|------|
| `code` | string | Python 3 源码（支持顶层 `await`），必需 |
| `description` | string | 5–10 词程序摘要，必需 |
| `timeout` | integer | 单次运行超时秒数，可选（默认 120s，默认上限 3600s，须 ≥1） |

- **运行环境**：`subprocess-python` 默认调用 `PATH` 中的 `python3`（可用 `[ptc].python_executable` 覆盖），要求 **Python ≥ 3.10**（`PtcConfig::validate` 启动期探测，低于 3.10 直接 fail-closed；macOS 15 自带 `/usr/bin/python3` 为 3.9.6，请换用 Homebrew/pyenv/uv 的 Python 3.10+ 或改用 `wasi-python`）。
- **内置对象与并发**：预注入 `tools`、`await gather(*aws)`、`inspect(*values)`、`ToolCallError` 与不可变 `Image` 句柄，同时注册 `sys.modules["tools"]` 兼容 `import tools`。只读工具按 `max_parallel_sub_calls` 滚动并发；写/命令/自定义顺序工具在读写锁屏障上串行化；嵌套 `Bash` 超时自动按外层剩余预算收紧（保留 2s 余量）。
- **错误、输出与限制**：`tools.Bash(...)` 普通非零退出返回结构化 `BashResult`（`exit_code`/`stdout`/`stderr`/`timed_out`）而不中断程序；`SafetyBlocked`/`Timeout`/`ArgumentInvalid`/`Aborted` 及其他失败抛出 `ToolCallError`。`inspect(*values)` 与有界 stdout/stderr 进入最终结果（超限落 `artifact://`，嵌套工具不单独截断），异常时附带已执行子调用摘要，`Image` 仅在 `inspect(img)` 时计入 `ImageBatchBudget`。禁止递归调用 `RunCode`、禁止调用 `Python`/`PythonSandbox` 及直调控制工具；`GoalReviewer` 固定为 `PtcMode::Off`。每次运行通过事件日志记录 `PtcRunSummary`。

## `TodoRead`

读取当前 session 持久化的权威 todo 状态（`todos.json`），返回 `revision`、状态计数、稳定 ID 与条目正文。

| 参数 | 类型 | 说明 |
|------|------|------|
| `include_completed` | boolean | 是否包含已完成条目，默认 `false` |

## `TodoWrite`

基于最新 `base_revision` 与稳定 ID 原子修改列表结构（至少包含一项变更，整批要么全部提交要么不生效）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `base_revision` | integer | 当前 todo revision，必填 |
| `add` | array | 新增 `pending` 条目（每项仅含 `content`） |
| `update` | array | 替换未完成条目正文（每项含 `id` 与 `content`） |
| `remove` | string[] | 删除非 active 条目的稳定 ID |

新条目始终为 `pending`（进入 `in_progress` 走 `TodoAdvance`）；已完成条目需先 `reopen` 才可改正文；active 条目需先 `pause` 或 `complete` 才可删除。上限：总计 256 项、单项正文 1024 字节、单次提交 128 项结构变更。

## `TodoAdvance`

基于最新 `base_revision` 原子转换条目进度状态（单次最多 128 项状态转换）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `base_revision` | integer | 当前 todo revision，必填 |
| `complete` | string[] | `in_progress → completed` |
| `activate` | string[] | `pending → in_progress` |
| `pause` | string[] | `in_progress → pending` |
| `reopen` | string[] | `completed → pending` |

同一 ID 不可在同一调用中重复出现，不可跳过合法来源状态；允许多个相关条目同时 `in_progress`。revision 过期、ID 缺失、非法转换或空更新均失败，需先 `TodoRead` 重算。

- **投影与持久化**：`TodoWrite`/`TodoAdvance` 成功时在 conversation 尾部追加增量 `<todo-event>` 与紧凑物化视图 `<current-todos>`，不改写已有消息前缀。恢复、fork 或压缩后文件 revision 领先活跃历史时追加 `TodoSync`，历史领先文件时 fail-closed。`<todo-sync>`/`<current-todos>` 属有损展示（超限时截短正文但保留真实 revision 与计数），权威读取以 `TodoRead` 为准。`todos.json` 通过同目录临时文件 + rename 原子替换，无跨进程锁，运行期间不支持外部热编辑。

## `PlanDraft`

创建、替换或取消当前计划草稿（`plan.draft`）。

| 参数 | 类型 | 说明 |
|------|------|------|
| `content` | string | 完整 Markdown 草稿；空字符串表示取消未确认草稿 |

- 通过 `PlanStore` 同目录原子替换；已存在已确认计划（`plan.md`）时拒绝创建或替换草稿；每次修改传完整草稿，勿用 `Write`/`Edit` 直接改内部计划文件。
- 草稿未确认时，投影保护最新成功且未取消的 `PlanDraft` 工具对不被折叠；取消草稿立即解除保护。写入失败返回错误，不产生空成功。

## `PlanConfirm`

确认并锁定当前 `plan.draft`（无参数），仅在用户明确确认后调用。

- 原子 rename 将 `plan.draft` 转为 `plan.md`，成功后追加 confirmed 内部 user transition，不强制压缩。文件变更与 conversation 追加通过 Plan transaction journal 协调，崩溃恢复自动回滚未绑定操作或幂等补齐已绑定结果与 transition。
- 历史压缩或正文折叠导致已确认正文不可见时，从 `plan.md` 投影 `<active-plan-checkpoint>`，不改动 immutable prefix；后续未确认草稿不覆盖已锁定正文追踪。失败调用不锁定草稿。

## `PlanClear`

在计划完成后清空当前计划（无参数）。

- 删除 `plan.md` 并清理遗留 `plan.draft`（确认计划不存在或为空时 fail-closed），成功后追加 cleared 内部 user transition 并同步退休未确认草稿与已确认正文可见性追踪，移除 `<active-plan-checkpoint>`。通过同一 Plan transaction journal 保证崩溃可恢复。

## `GoalRead`、`GoalDraft` 与 `GoalReview`

- **`GoalRead`**：默认启用，无必填参数，读取当前完整 Goal 契约或待确认草案（超长结果走 artifact 保护）。
- **`GoalDraft`**：主代理默认可用，仅用于替换未确认 proposal，要求精确 `draft_id` 与 `revision`；原始请求、验收方式与预算由宿主持有，模型无确认入口。
- **`GoalReview`**：固定位于主代理默认工具面，仅在宿主 agent 的候选绑定提交轮可成功调用（审核子代理无此工具）。只读审核子代理返回描述性报告后，宿主 agent 通过 `GoalReview` 提交 `decision`（`continue`/`complete`/`blocked`）、`summary`、未完成时的 `next_step`（仅 `blocked` 填 blocker 依赖说明，可选 `remaining_requirements`）；runtime 自动绑定候选、报告与证据，解码后的结论校验拒绝返回具体工具错误供同轮纠正，不消耗通用格式恢复窗口。显式工具白名单必须包含 `GoalReview`，否则确认或恢复 Goal 将被拒绝。`GoalReport` 不是可用工具；完整契约与验收规则见 [Goal 契约](goals.md)。

## `SubAgent`

启动子代理执行独立或延续任务。

| 参数 | 类型 | 说明 |
|------|------|------|
| `prompt` | string | 子代理任务描述，必需 |
| `description` | string | 简短描述，可选，持久化为 label |
| `fork` | boolean | 是否继承父会话完整状态，默认 `false` |
| `model` | string | 可选，仅接受 `ModelResolver` 别名或当前实际模型 |

| 模式 | 上下文 | 适用场景 |
|------|--------|----------|
| 独立模式（`fork: false`） | 新建独立 session | 独立文件调查、搜索、隔离验证 |
| Fork 模式（`fork: true`） | 克隆父会话完整目录（跳过已有 `subagents/`） | 需要继承父上下文的延续任务 |

- **并发与深度**：单批最多 20 个并发，超出排队并按输入顺序回填。最大嵌套深度由 `sub_agent_max_depth` 控制（默认 1），达上限时隐藏工具且运行时返回 `SafetyBlocked`。
- **Fork 与输出**：Fork 在子 runtime 启动前克隆目录并按项检查取消，重新初始化身份与遥测，artifact 序号从克隆 index 最大值续写。返回格式为 `[sub-agent <id>] <status> (in=<n>, out=<n>)` + 最后一条非空 assistant 全部 text 块（失败/超时追加有界 `diagnostic:`）；父模型默认不见子代理 thinking，展示侧 `SubAgentOutput` 传输有界 thinking/text，完整内容保留在子会话。
- **超时与元数据**：`sub_agent_timeout_secs` 从获得并发名额起算（含 setup+run，不含排队），超时映射为 `Failed(Timeout)`。`_mink.sub_agent` 记录 `session_id`/`label`/`mode`/`depth`/`status`/`stop_reason`/`usage`/`elapsed_ms`（未测量时标记 `usage_known`/`elapsed_known=false`）。

## `SelectProjection`

拉起只读策划子流程（ForkCurator）双向重排当前对话视图：折叠已完成整轮（`T<n>`）或过期中间工具交换（`T<n>.<step>`），或将已 `[omitted]` 历史按原文恢复（restore）回视图。只改视图，不改写磁盘历史。

| 参数 | 类型 | 说明 |
|------|------|------|
| `reason` | string | 说明当前阶段为何可折叠，或为何需要恢复已折叠细节，必需且非空 |
| `focus` | string | 可选；写结论前列出必须保留的实测数字/路径/校验结果，恢复时点名 `T<n>`/`T<n>.<step>` 或主题 |

- **启用与调用约束**：元数据为 `ApprovalTier::Write` + `ToolResultKind::Control`（`mutating`、`explicit_only`），仅在 `[context] strategy = "fork_curator"`（或 `MINK_CONTEXT_STRATEGY=fork_curator`）且非 scoped child 时可用；显式白名单包含它但策略非 `fork_curator` 时会话创建直接报错。必须单独调用，与其他工具同批或同批重复调用均非错误跳过。
- **冷却与收益门槛**：记账仅在成功提交时发生（`unchanged`/跳过不锁冷却）；距上次提交上下文增量不足输入限额 10% 时跳过，单轮硬上限 8 次（压缩后清空基线，`auto_threshold` 提交同步冷却基线）。主动纯省略要求净降幅 ≥30%（存在未解析省略区间时提高至 50%），自动触发要求 ≥10%；无可恢复历史且理论最大收益不足基础门槛时直接跳过。`restore` 若未真正减少省略区间，不享豁免，仍须满足纯省略门槛。
- **保护边界**：`auto_threshold` 只折叠不恢复。已完成历史轮可整轮折叠；当前轮开场 user prompt、同轮 human guidance、计划态、最新 todo revision 与受保护证据尾永不折叠。证据尾从最新已提交消息向前覆盖本轮最近 3 条 `tool_result`（估算 token 封顶 8000，最新 1 条必留，不越本轮起点或已省略区间，调用+结果成对保护）。
- **只读策划与视图格式**：策划子流程仅能经 `Read`/`Grep` 访问 `session://current*`（`/turns`、`/message/<idx>`、`/plan`），复用主会话请求前缀以对齐缓存，用量计入父会话 `usage.jsonl`（`UsageKind::SubAgent`）与 `stats.json`。frozen header 标注 `view: N messages, ~X tokens (~P% of limit)`，省略区间以半开 `[#s,#e)` 原位标记（长列表折叠为 `N spans ([#first,#last))`）。返回 `Projection updated (...)` / `Projection unchanged: ...` / `Projection skipped: ...`，并记录 `EventLog::ContextProjection`。设计原理见[状态、投影与多模态](../concepts/context.md)。
