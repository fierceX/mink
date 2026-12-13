# 工具参考

> 更新日期：2026-12-13

内置工具 schema、结果和资源协议。

## `Read`

读取文件内容或轻量资源。

| 参数 | 类型 | 说明 |
|---|---|---|
| `path` | string | 文件路径或资源 URL |
| `limit` `offset` `range` `path_range` `path_selector` `selector` | integer/string | 兼容字段：接受但忽略 |

- `path` 支持 selector：`file:10-20`、`file:10+5`、`file:raw`、`file:raw:10-20`。
- 兼容字段（外部 agent 框架的读参习惯）只解析不实现：调用成功并按 `path` 语义读取；真正未知的字段仍 fail closed。
- `hashline` 模式下，本地非 raw 输出包含基于完整文件内容的 snapshot header 和行号：

```text
[src/foo.rs#0A3B]
41:fn target() {
42:    ...
```

- `:raw` 禁用 header 和行号，且不生成 snapshot、不推进 seen-lines；Hashline Edit 仍要求先有一次非 raw 可编辑 Read。
- `replace` 模式保持普通行号输出，不生成 Hashline tag。resource/VFS Read 始终只读且不生成 tag。
- 注入 VFS 后，普通路径读取虚拟文件并显示只读标记，不生成 snapshot；selector 和 `:raw` 语义保持一致。
- `artifact://<id>` 可读取被截断工具输出，支持同样的行 selector；恢复和 fork 后引用保持稳定。
- `skill://list` / `skill://list/all` / `skill://<name>` / `skill://<name>/<relative-path>` 可通过当前 `Read` provider 读取可用 skills，列表、诊断视图、正文和 filesystem-backed skill 子资源来自同一 capability snapshot。`skill://all` 是 `skill://list/all` 的兼容别名；built-in/runtime skill 只支持读取正文，不支持子资源。selected skill 正文直接进入 prompt，不依赖此 provider。
- `rule://list` / `rule://<name>` 可读取可用 rules。
- `session://current`、`session://current/turns`、`session://current/stats`、`session://current/messages`、`session://current/history`、`session://current/artifacts` 可读取当前 session 状态；`session://current/turns` 是干净逐轮投影（过滤内部轮次与工具输出），`session://current/history` 是原始 transcript。
- 默认可读整文件，但大文件超过工具结果上限时返回头尾预览 + 行数 + selector 示例。
- 会话内重复读取同一未变更文件返回 "unchanged, no edits since. Reuse that content." 短响应（Read memo，本地文件）；Write/Edit 成功后失效，压缩后强制重读。
- 除 `path` 与上表兼容字段外不接受其它字段（真正未知的字段 fail closed）；行范围用路径选择器表达。
- 搜索具体内容时优先用 `Grep`，定位后再用 `Read` path selector 读取目标范围。
- UI 展示会额外加 `Read(path) [lines, bytes]` 摘要。
- **多模态读图**（会话开启图片能力时）：`Read` 本地图片（PNG/JPEG/GIF/WebP，magic
  嗅探）或 `image://sha256:<hex64>` 引用会捕获图片并附加到下一次 LLM 请求；结果展示
  文本摘要 `Image: WxH MIME (bytes) — path` 与 `[The image will be attached to the
  next model request.]`。图片路径不支持行 selector / `:raw`；默认限额 600 张/批、
  16MB 单批原始字节、16MB 单图、16384px 边长、1600 万像素（`[provider.image]` 可
  覆盖）。
- 已消费引用在下一次请求后投影为文本提示（`[Previously attached image: ...]`）；
  需要重新看图用 `Read image://sha256:<hex64>`（幂等）。能力关闭时图片走普通文本路径，
  `image://` 保持未知 scheme fail-closed。图片不写入 `artifacts/`。
- TUI 的 `Ctrl+V` 粘贴（见 [快速开始](../guides/images.md#粘贴图片ctrlvmacos)）不改变这里的捕获语义：
  它只把剪贴板 PNG 暂存为绝对路径并写进用户消息，图片仍必须经 `Read` 捕获。

## `Write`

覆盖写入文件。

| 参数 | 类型 | 说明 |
|---|---|---|
| `path` | string | 文件路径 |
| `content` | string | 完整文件内容 |

- 自动创建父目录。
- 写入上限默认 `FILE_WRITE_MAX_BYTES=1048576`。
- 这是覆盖写入，不是追加。
- UI 展示会加 `Write(path) [lines, bytes]` 摘要。

## `Edit`

编辑已有文件。runtime 启动时由 `edit_mode` 固定为一种协议；同一次模型请求只会看到该
模式的 schema 和提示词。`path + patch`、`@PATH#TAG` 和
`old_string/new_string` 不是有效输入。

### Hashline（默认）

唯一参数是 `input`：

```json
{"input":"[src/foo.rs#0A3B]\nPUT 41:\n+    return new_value;\nPUT >55:\n+println!(\"done\");"}
```

- section header 为 `[PATH#TAG]`，支持 quoted path 和单次调用中的多个文件。
- 支持 `PUT N.=M:`（以及 `PUT N:`/`PUT N-M:` 别名）、`PUT <N:`、`PUT >N:`、
  `PUT <1:`、`PUT >$:`、`CUT N.=M [@register]`、`PUT <N|>N|<1|>$ [@register]`、
  `PUT N.=M @register`、`REM` 和 `MV DEST`。
- 范围端点可改用**行文本锚点**：`PUT 'start line text'..'end line text':` /
  `CUT 'start'..'end':`（单/双引号）。锚点按 trim 后精确匹配文件行且必须唯一；
  范围边界由行文本匹配决定（消除行号 ±1 行静默错误），0 匹配与多匹配均为可诊断
  错误并保持 fail-closed。锚点文本内的 `*` 等符号按普通字符解析。
- body 的每一行以 `+` 开头；坐标始终引用 snapshot 的原始行，不因前序操作位移。
- 匿名 `CUT` 只在当前 Edit 调用内可用；命名寄存器（例如 `@saved`）保存在 session runtime，
  可跨 section、跨文件、跨 Edit 调用重复读取。
- snapshot 保存完整规范化文本和 seen-lines；同内容复用版本。上限为 30 个路径、每路径
  4 个版本、全局 64 MiB。
- 当前文件发生无关漂移时，所有锚点只有在能唯一映射且共享同一偏移时才恢复；目标已改、
  删除、拆分、上下文重复或偏移不一致均 fail closed。只有 HEAD/TAIL 操作可在 stale 内容上
  直接应用并返回 warning。
- `edit_enforce_seen_lines=true` 时，只允许锚定 Read/Grep 实际完整展示的行。有限错误回显会
  授权同 tag 直接重试；超长/超宽回显不会更新授权。
- 相同输入连续三次产生 no-op 时第三次升级为失败。多文件先全部预检，再顺序提交；中途失败
  会列出已提交、失败和未提交文件，但不宣称跨文件原子性。
- 明确不支持上游的 `N*` Block locator（非合法语法，按行号解析自然拒绝）；
  Mink 不引入 tree-sitter block resolver。

### Replace

```json
{
  "path": "src/foo.rs",
  "edits": [{"old_text": "old()", "new_text": "new()", "all": false}]
}
```

- `old_text` 不得为空；默认要求唯一匹配，歧义时返回候选行和预览；`all: true` 替换全部。
- edits 按顺序执行，后一个基于前一个结果；后续失败不回滚已经成功提交的 edit。
- 先执行 exact；没有 exact 时，对与 `old_text` 行数相同的候选窗口做空白/兼容标点归一化、
  相对缩进建模和字符相似度评分，并按上游 dominant-candidate 规则选取唯一候选。新文本会
  依照实际命中窗口转换缩进。
- `edit_fuzzy_match` 控制模糊阶段，`edit_fuzzy_threshold` 默认为 `0.95`。多个高置信度候选
  始终拒绝，不任意选择第一个；失败诊断包含最近相似度、差异行和有限预览。
- 不创建不存在的文件，只允许唯一 workspace suffix 路径恢复；保留 BOM、CRLF/LF 和末尾换行。

## `Bash`

执行 shell 命令。

| 参数 | 类型 | 说明 |
|---|---|---|
| `command` | string | shell 命令 |
| `timeout` | integer | 单条命令超时秒数，可选 |

- 命令在当前会话 `cwd` 下通过 `bash -lc` 执行。
- 空命令和危险命令会被安全策略拒绝；`rm -rf` 类删除按目标判定：目标先经受限 POSIX 词法解析（转义/引号）与 symlink 感知的真实路径解析（`realpath(strict=False)` 语义），`/`、`/*` 与临时目录之外的真实目标仍被拒绝（`/tmp`、`/var/folders` 等临时目录放行）；命令替换/变量/字符类/花括号/重定向/未闭合引号等不可静态确定的目标保守拦截。
- 用于读文件、搜索内容或发现路径的 Bash 命令照常执行，并在结果尾部附一行软提示（`Hint: prefer <Provider> for <purpose>.`）引导后续调用改用 `Read`、`Grep` 或 `Glob`；误用检测只附加提示，不拒绝调用。
- 当 `Write` 或 `Edit` 同时位于模型工具 surface 时，系统提示词要求文件创建、完整覆盖和锚定修改优先使用专用 provider，不使用 Bash 重定向、heredoc、sed 或 awk 代替。
- 恢复首步守卫生效后，首个 Bash 调用还要单独满足 `FocusedVerificationExec`。这只是
  恢复首步资格，不改变普通 Bash 的误用提示；
- 显式 `timeout` 为 `1..=tool_timeout_max` 时按原值执行；超过 `tool_timeout_max` 直接报错（fail closed），`0` 回退到全局 `tool_timeout`；未设置 `tool_timeout` 时默认值稳定夹在 5 到 `tool_timeout_max` 秒之间。`tool_timeout_max` 默认 7200 秒，可在 `[tools]` 中配置，最低 5 秒。
- Ctrl+C / interrupt 会尝试中断子进程，返回 exit code 130 语义；只有运行库中断路径会标注 `command interrupted`，命令自行 `exit 130` 属于普通非零退出。
- 失败分类优先采用进程监督事实（超时 → `Timeout`，中断 → `Interrupted`，信号终止/非零退出 → `ProcessFailed`）；输出文本中的 `timeout` 等词不会改变分类。
- stdout 和 stderr 合并返回，非零退出码会追加提示。

## `Python`

执行 Python 脚本（宿主环境）。可使用完整 Python 生态：网络、子进程、C 扩展均可用。
如需沙箱隔离环境，使用 `PythonSandbox` 工具。

| 参数 | 类型 | 说明 |
|---|---|---|
| `script` | string | 内联 Python 代码 |
| `script_file` | string | Python 文件路径 |
| `timeout` | integer | 超时秒数，可选 |
| `command` `code` | string | 兼容字段：接受但忽略 |

- `script` 和 `script_file` 必须二选一，不能同时提供。
- 兼容字段（外部框架的 `command`/`code` 习惯）只解析不实现：脚本体仍来自 `script`/`script_file`；真正未知的字段仍 fail closed。
- 在当前会话 `cwd` 下使用 `python3 -B -W ignore -c` 执行。
- 显式 `timeout` 为 `1..=tool_timeout_max` 时按原值执行；超过 `tool_timeout_max` 直接报错（fail closed），`0` 回退到全局 `tool_timeout`；未设置 `tool_timeout` 时默认值稳定夹在 5 到 `tool_timeout_max` 秒之间。`tool_timeout_max` 默认 7200 秒，可在 `[tools]` 中配置，最低 5 秒。
- Ctrl+C / interrupt 会杀掉脚本并返回 interrupted 提示。
- 失败分类同样基于进程监督事实（超时/中断/信号终止/非零退出），不依赖输出关键词。

## `PythonSandbox`

在 CPython WASI 沙箱中执行 Python 代码。基于 wasmtime + CPython WASI（Brett Cannon 的 cpython-wasi-build），提供 WASI 级进程隔离。

仅配置的目录有读写权限，无子进程、无网络、无 C 扩展，完整 CPython 标准库可用。
默认不进入工具 surface；在 `enabled_tools` 中显式列出 `PythonSandbox` 后启用。
兼容字段与 `Python` 相同（`command`/`code` 接受即忽略）。

### python.wasm 说明

沙箱使用的 `python.wasm` 是 CPython 3.13+ 编译为 WASI 的二进制，需单独下载：

```bash
curl -sL "https://github.com/brettcannon/cpython-wasi-build/releases/download/v3.13.13/python-3.13.13-wasi_sdk-24.zip" -o python-wasi.zip
unzip python-wasi.zip -d cpython-wasi
```

项目结构：
```
cpython-wasi/
├── python.wasm          # ~29MB
├── lib/python3.13/      # 标准库
└── LICENSE
```

### 参数

| 参数 | 类型 | 说明 |
|---|---|---|
| `script` | string | 内联 Python 代码 |
| `script_file` | string | Python 文件路径 |
| `timeout` | integer | 超时秒数，可选，默认 30，范围 5-300 |

- 显式 `timeout` 为 `1..=300` 时按原值执行；超过 300 秒直接报错（fail closed），`0` 回退到 `[sandbox_python].timeout` 配置（默认 30，并钳制到 5-300）。

### 限制
- 完整 CPython 标准库（json/csv/re/math/datetime/xml 等）
- 无 C 扩展（numpy/pandas/lxml 不可用）
- 无子进程、无网络
- 仅配置的目录可读写

### 路径规则

通过 `os.chdir` 注入使相对路径自然工作：
```python
open("./output/f.txt", "w")                  # 相对路径 ✅
open("/absolute/path/to/project/output/f.txt", "w")  # 绝对路径 ✅
```

## `Glob`

文件路径匹配。

| 参数 | 类型 | 说明 |
|---|---|---|
| `pattern` | string | glob 模式 |
| `path` | string | 搜索目录，可选，默认当前目录 |

- 本地后端基于 ripgrep 的 `ignore::WalkBuilder` 和 `OverrideBuilder`，语义对齐 `rg --files -g <pattern>`，不依赖外部 `rg` 二进制；注入 VFS 后由后端枚举虚拟路径。
- 用于快速发现文件，不读取文件内容。
- `path` 为空或相对路径时基于当前会话 `cwd` 解析。
- VFS 模式下 `path` 是虚拟根路径，不与宿主 `cwd` 拼接。
- pattern 使用 `rg -g` override glob 语义；VFS 调用前仍由工具层校验。
- 裸文件名 glob 会递归匹配，例如 `*.rs` 匹配任意目录下的 Rust 文件；带路径分隔符的模式按相对路径匹配，例如 `src/*.rs` 只匹配 `src` 当前层，`src/**/*.rs` 匹配所有子层。
- `!pattern` 表示排除匹配项，和 `rg -g '!pattern'` 一致。
- 没有匹配时返回空输出，和 `rg --files -g` 一致。
- 遍历达到上限或跳过不可读路径时，会在结果末尾追加诊断行，提示结果可能不完整。
限制：
- 最多遍历 `max_search_files`（默认 5000）个文件后截断，可通过 `.minkrc` 的 `[tools] max_search_files` 或环境变量 `MAX_SEARCH_FILES` 调整。
- 输出超过 100KB 时搜索工具会先截断；最终工具结果还会受 `tool_result_max_bytes` 保护，超长内容可能落到 `artifact://<id>`。
- 遍历跳过不可读路径时追加诊断行。

## `Grep`

内容搜索。

| 参数 | 类型 | 说明 |
|---|---|---|
| `pattern` | string | 正则表达式 |
| `path` | string | 文件、目录或 registered resource URL，可选 |
| `glob` | string | 本地/VFS 文件过滤，可选 |
| `context` | integer | 匹配前后上下文行数，可选 |
| `head_limit` `output_mode` `-i` | integer/string/boolean | 兼容字段：接受但忽略 |

- 本地后端基于 ripgrep 的 `ignore::WalkBuilder`、`OverrideBuilder`、`grep-regex`、`grep-searcher` 和 `grep-printer`，语义和输出对齐 `rg -n/-C -g`，不依赖外部 `rg` 二进制；注入 VFS 后由后端搜索虚拟内容。
- 兼容字段（外部框架习惯）只解析不实现：结果与只传 `pattern`/`path`/`glob`/`context` 时一致，`head_limit` 不改变 `max_search_results` 上限；真正未知的字段仍 fail closed。
- registered resource URL 由 `ResourceRouter` 解析后直接搜索返回文本，例如 `session://current/history`；resource path 不接受 selector 或 glob。
- 优先用于定位编辑目标。
- `path` 为空或相对路径时基于当前会话 `cwd` 解析；`glob` 过滤使用 `rg -g` override glob 语义。
- VFS 模式下 `path` 是虚拟根路径，不与宿主 `cwd` 拼接；regex 和文件 glob 在调用后端前仍由工具层校验。
- `context` 用于定位目标；Hashline 模式下可直接使用每个本地文件结果的 `[PATH#TAG]` 和实际展示行编辑。
- 输出采用 rg 标准格式：匹配行为 `path:line:content`，上下文行为 `path-line-content`，上下文块之间为 `--`。
- 未匹配内容时返回空输出；遍历达到上限或跳过不可读路径时，会追加诊断行。
限制：
- 最多遍历 `max_search_files`（默认 5000）个文件后截断。
- 最多返回 `max_search_results`（默认 1000）行匹配结果后截断。
- 可通过 `.minkrc` 的 `[tools] max_search_files`/`max_search_results` 或环境变量 `MAX_SEARCH_FILES`/`MAX_SEARCH_RESULTS` 调整。
- 输出超过 100KB 时搜索工具会先截断；最终工具结果还会受 `tool_result_max_bytes` 保护，超长内容可能落到 `artifact://<id>`。

截断提示含义：

- `scanned first N files`：触发 `max_search_files` 文件遍历上限。
- `truncated at N results`：触发 `max_search_results` 匹配结果数上限。
- `output > 100000 bytes`：触发搜索工具内部输出字节上限，和文件数/结果数上限无关。
- `[Full output: artifact://...]`：触发统一工具结果保护，完整输出已写入 session artifact。

## `WebSearch` 与 `WebFetch`

两个只读工具由 [端点开关和独立检索凭据](configuration.md#网页搜索与读取) 启用，并受工具选择和审批控制。

| 工具 | 参数 | 结果 |
| --- | --- | --- |
| `WebSearch` | `query` 为 1–128 个 Unicode 字符且含非空白字符，`count` 可选，范围 1–50，默认 10 | 标题、链接、摘要和可用的站点及发布日期。零命中返回空结果数组。 |
| `WebFetch` | `url` 为含主机且无凭据的 HTTP(S) URL，最长 8192 字符 | 标题、请求链接与网页 Markdown 正文。 |

Mink 向 `[web.retrieval]` 指定的服务发送 DeepSeek 兼容请求。工具输出使用统一字节预算和 Artifact 机制。中断会取消本地等待。 [DeepSeek 网页搜索与抓取](https://api-docs.deepseek.com/zh-cn/guides/search/)

## `TodoRead`

读取当前 session 的持久化 todo 状态。结果包含 revision、状态计数、稳定 ID 和条目正文；
默认省略已完成条目。

| 参数 | 类型 | 说明 |
|---|---|---|
| `include_completed` | boolean | 是否返回已完成条目，默认 `false` |

## `TodoWrite`

基于 `TodoRead` 或最新成功 todo 事件返回的 revision 和稳定 ID，原子修改列表结构。

| 参数 | 类型 | 说明 |
|---|---|---|
| `base_revision` | integer | 当前 todo revision，必填 |
| `add` | array | 新增 `pending` 条目；每项只含 `content` |
| `update` | array | 替换未完成条目正文；每项必须包含 `id` 和 `content` |
| `remove` | string[] | 删除非 active 条目的稳定 ID |

新条目始终从 `pending` 开始；进入 `in_progress` 必须使用 TodoAdvance。已完成条目必须先
reopen 才能修改正文；active 条目必须先 pause 或 complete 才能删除。TodoWrite 不修改任何
条目的状态。至少提供一个结构变更，同一批中的所有变更要么一起提交，要么全部不生效。
Todo 列表最多包含 256 项，单项正文最多 1024 字节，单次调用最多提交 128 个结构变更。

## `TodoAdvance`

基于最新 revision 原子转换一个或多个条目的进度状态。

| 参数 | 类型 | 说明 |
|---|---|---|
| `base_revision` | integer | 当前 todo revision，必填 |
| `complete` | string[] | `in_progress → completed` |
| `activate` | string[] | `pending → in_progress` |
| `pause` | string[] | `in_progress → pending` |
| `reopen` | string[] | `completed → pending` |

同一 ID 不能在一个调用中出现多次，也不能跳过合法来源状态。多个相关条目可以同时
`in_progress`，工具不会自动选择下一项或强制逐项执行。revision 过期、ID 不存在、非法转换、
重复 ID 或空更新都会失败，调用方需要重新 TodoRead 后重算。
单次调用最多提交 128 个状态转换。

TodoWrite / TodoAdvance 的成功结果都在 conversation 尾部追加两部分：本次增量
`<todo-event>`，以及包含 revision、状态计数和当前 active batch 的 `<current-todos>` 紧凑
物化投影。它们不会在每次请求前重新插入状态，因此不会因 todo 更新改写已有消息前缀。
恢复、fork 或压缩后若文件 revision 领先活跃历史，runtime 追加一次 TodoSync；历史 revision
领先文件时 fail closed。`TodoRead` 返回完整权威内容；而 `<todo-sync>`/`<current-todos>`
是**有损展示**：额度不足时按条目截短正文（revision 与状态计数保持真实），不能当作权威读取。

状态保存在 session 的 `todos.json`，包含格式版本、revision、下一个 ID 序号和条目数组。
文件通过同目录临时文件和 rename 原子替换；缺失文件表示空列表，损坏或不支持的版本会在
runtime 启动时 fail closed。

`TodoStore` 由单个 runtime 持有并在进程内串行化更新，不提供跨进程文件锁；不要让多个 runtime
并发写同一个 session。runtime 运行期间也不支持通过外部编辑 `todos.json` 热更新状态。

## `PlanDraft`

创建、替换或取消当前计划草稿。

| 参数 | 类型 | 说明 |
|---|---|---|
| `content` | string | 完整 Markdown 草稿；空字符串表示取消未确认草稿 |

- 草稿写入由 `PlanStore` 在同目录原子替换。
- 已确认计划存在时拒绝创建或替换草稿。
- 草稿未确认时，投影会把最新成功且未被取消的 `PlanDraft` 的 tool_use/tool_result 对视为不可折叠状态；取消草稿会立即解除该保护。`PlanConfirm` 后正文可由 `plan.md` checkpoint 接管。
- 每次修改都传完整草稿，不使用 `Write` / `Edit` 操作内部计划文件。
- 写入失败会返回错误结果，不会产生空成功。

## `PlanConfirm`

确认并锁定当前 `plan.draft`。

无参数。

- 仅在用户明确确认计划后调用。
- 通过原子 rename 触发 `plan.draft -> plan.md`，草稿文件随之消失。
- 成功工具结果写入后追加 confirmed 内部 user transition，不强制上下文压缩。
- 文件变更通过 session 内的 Plan transaction journal 与 conversation 追加协调；崩溃恢复会
  回滚尚未绑定成功结果的操作，或幂等补齐已经绑定的结果和 transition。
- 历史已压缩或正文被折叠时，从 `plan.md` 投影 `<active-plan-checkpoint>`，不改变 immutable prefix。
- 投影以 `plan.md` 为权威：最新 confirmed transition 保留；最近一次成功 `PlanConfirm` 锁定的 `PlanDraft` tool_use 正文用于判断 checkpoint 是否重复，后续未确认草稿不会覆盖它；`PlanConfirm` 结果只是短回执。checkpoint 只在正文不可见时挂载。
- 失败的 `PlanConfirm` 不会锁定草稿；失败会原样进入工具结果。
- 状态转换由类型化 `PlanCommand` 和 `PlanStore` 处理，失败会原样进入工具结果。

## `PlanClear`

清空当前计划。

无参数。

- 在计划完成后调用。
- 删除 `plan.md` 并清理可能遗留的 `plan.draft`；确认计划不存在或为空时 fail closed。
- 成功工具结果写入后追加 cleared 内部 user transition，不强制上下文压缩。
- 最新 cleared transition 保留在投影中；它之前的旧 `PlanDraft` 正文可折叠，`plan.md` checkpoint 随之移除。成功的 `PlanClear` 会同时退休未确认草稿与已确认正文的可见性追踪；失败的 `PlanClear` 不改变投影状态。
- 文件变更与 conversation 追加使用同一可恢复 Plan transaction journal。
- 下一次 LLM 请求不再注入动态计划，immutable prefix 保持不变。
- 状态转换由类型化 `PlanCommand` 和 `PlanStore` 处理，失败会原样进入工具结果。

## `SubAgent`

启动子代理执行任务。

| 参数 | 类型 | 说明 |
|---|---|---|
| `prompt` | string | 子代理任务描述，必需 |
| `description` | string | 简短描述，可选；持久化为 label |
| `fork` | boolean | 是否继承父会话上下文，默认 false |
| `model` | string | 可选；仅接受 `ModelResolver` 别名或当前实际模型 |

模式：

| 模式 | 上下文 | 适用 |
|------|--------|------|
| 独立模式 | 新 session | 独立文件调查、搜索、隔离验证 |
| Fork 模式 | 继承父会话完整 session 状态 | 需要父上下文的延续任务 |

行为：

- 同一批 SubAgent 最多 20 个并发；第 21 个及以后排队等待名额，结果按输入顺序回填。
- 子代理不能超过 `sub_agent_max_depth`（默认 1）；到达上限时工具从子代理 surface 隐藏，运行时返回 `SafetyBlocked`。
- Fork 在 child runtime 初始化前克隆完整 session 目录（跳过已有 `subagents/`）；child 身份与遥测重新初始化，克隆按目录项检查取消。
- Fork 后 artifact 从克隆 index 的最大序号继续写入，不覆盖父历史正文。
- 子代理完成时通过 parent display 发送展示侧有界的 thinking/text（TUI 详情），但父模型可见结果默认不含 thinking；完整内容仍保留在子会话。
- tool result 格式为 `[sub-agent <id>] <status> (in=<n>, out=<n>)` + 最后一条非空 assistant 的全部 text 块；失败/超时追加有界 `diagnostic:` 段。
- 子代理失败/超时仍映射为 `ToolStatus`（`TimedOut` → `Failed(Timeout)`）；`sub_agent_timeout_secs` 从获得名额后起算并覆盖 setup+run，不含排队。
- `_mink.sub_agent` 携带 session_id/label/mode/depth/status/stop_reason/usage/elapsed_ms；`elapsed_ms` 同为 setup+run，不含排队；未测量时带 `usage_known/elapsed_known=false`。
- 父 display 的 `SubAgentOutput` 只发送展示侧有界的 thinking/text，完整内容仍保留在子会话与 tool result/artifact 路径。

## `RunCode`（Python PTC）

通过一段 Python 3 程序（支持顶层 `await`）在代码内编排运行时工具，启用方式由 `PtcMode` 控制：

- `off`（默认）：隐藏 `RunCode` 与 `<ptc-sdk>`，所有行为与未引入 PTC 前字节级一致。
- `tool`（别名 `hybrid`，推荐开启档）：`RunCode` 与普通工具共同出现在 wire `tools` 中，`<ptc-sdk>` 仅补充调用规范、返回值类型与仅限 SDK 的工具，不重复输出 wire 工具完整参数 schema；适合单步/独立并行走原生直调、循环/过滤/依赖编排走 `RunCode`。
- `exclusive`：wire `tools` 保留 `RunCode` 与规划/任务/目标/委派等直调控制工具（`TodoRead`/`TodoWrite`/`TodoAdvance`/`PlanDraft`/`PlanConfirm`/`PlanClear`/`GoalRead`/`GoalDraft`/`GoalReview`/`SubAgent`），工作区数据/文件/搜索/命令工具迁移到 `<ptc-sdk>`，由 `RunCode` 内通过 `await tools.<Name>(...)` 调度。

| 参数 | 类型 | 说明 |
|---|---|---|
| `code` | string | Python 3 程序源码（支持顶层 `await`），必需 |
| `description` | string | 5–10 词程序摘要，必需 |
| `timeout` | integer | 单次运行超时秒数，可选（默认 120s，默认上限 3600s；必须 >= 1） |

- `subprocess-python` 后端默认调用 `PATH` 中的 `python3`（可通过 `[ptc].python_executable` 覆盖），要求 **Python ≥ 3.10**（原生支持 PEP 604 联合类型、`match`/`case` 与 `zip(..., strict=True)` 等现代语法；启动期在 `PtcConfig::validate` 探测版本，低于 3.10 直接 fail-closed 报错；macOS 15 系统 `/usr/bin/python3` 为 3.9.6，请使用 Homebrew/pyenv/uv 安装的 Python 3.10+ 或改用 `wasi-python` 后端）。
- 运行时内预注入全局对象 `tools`、`await gather(*aws)`、`inspect(*values)`、`ToolCallError` 与不可变 `Image` 句柄，同时注册合成模块 `sys.modules["tools"]` 兼容 `import tools` / `from tools import ...` 写法。
- 只读工具可按 `max_parallel_sub_calls` 滚动并发执行；写类、命令与自定义顺序工具自动在读锁/写锁屏障上串行化；嵌套 `Bash` 超时自动按外层 `RunCode` 剩余预算收紧（保留 2s 余量）。
- `tools.Bash(...)` 正常非零退出返回结构化 `BashResult`（含 `exit_code`/`stdout`/`stderr`/`timed_out`）而不中断整段 `RunCode`；`SafetyBlocked`/`Timeout`/`ArgumentInvalid`/`Aborted` 及其他工具失败抛出 `ToolCallError`。
- `inspect(*values)` 与有界 stdout/stderr 进入 `RunCode` 最终结果（超限走 `artifact://` 落盘，嵌套工具不单独截断）；异常失败时额外附带失败前已执行的子调用摘要；多张 `Image` 句柄仅在 `inspect(img)` 时计入 `ImageBatchBudget`。
- 禁止递归调用 `RunCode`、禁止从 PTC 内调用 `Python`/`PythonSandbox` 及直调规划/控制工具；`GoalReviewer` 固定降为 `PtcMode::Off`。每次运行结束后通过事件日志记录 `PtcRunSummary` 遥测。

## `SelectProjection`

重排当前对话视图：拉起一个只读策划子流程（ForkCurator），双向调整视图 —— **折叠**已完成的整轮（`T<n>`）或过期中间工具交换（`T<n>.<step>`），或把已 `[omitted]` 的历史 **按原文恢复（restore）** 回当前视图。两种方向都只改视图，不改写磁盘历史。

| 参数 | 类型 | 说明 |
|---|---|---|
| `reason` | string | 为什么当前阶段已结束（折叠），或为什么需要再看到已折叠的细节（恢复），必需且非空 |
| `focus` | string | 可选；下一步只差写结论时，列出结论必须引用的实测数字、路径与校验结果；需要回看已折叠历史时，点名要恢复的 `T<n>` / `T<n>.<step>` 或主题 |

- 工具元数据为 `ApprovalTier::Write` + `ToolResultKind::Control`，`mutating` 且 `explicit_only`。
- **与 `fork_curator` 成对**：仅当 `[context] strategy = "fork_curator"`（或 `MINK_CONTEXT_STRATEGY=fork_curator`）且角色不是 scoped child 时进入 surface；`enabled_tools` 存在时必须列出它。显式白名单选中它而策略不是 `fork_curator` 时 surface 解析直接 `bail!`，**会话创建失败**（不是隐藏工具）。
- **必须单独调用**：与其它工具同批时非错误跳过（`Projection skipped: call SelectProjection on its own, after this batch finishes.`）；同一批最多一次（`at most one SelectProjection per tool batch.`）。
- 每轮（同一用户输入内）记账只在**已提交**时发生，`unchanged` 与任何跳过都不锁冷却：距上次成功提交的上下文增量不足输入限额的 10% 时非错误跳过（不调用 curator），硬上限 8 次只作抖动兜底；压缩完成后清理冷却基线，`auto_threshold` 入口提交后同步模型路径的冷却基线。
- **前置算账**：候选为空（`no eligible candidate messages`）或理论最优不能严格减小（`insufficient eligible token reduction (before -> best)`）时不调用 curator，直接 `unchanged`；带 `restore` 的显式请求（已有省略区间时）不受这条短路约束。
- **折叠保护**：`auto_threshold` 只折叠不恢复。已完成的历史轮次可整轮折叠（含其 user prompt）；当前正在执行的轮次开场 user prompt、同轮 human guidance、计划态、最新 todo revision 与最近工具证据永不折叠。
- **恢复门槛**：`restore` 生效后若最终省略集未真正减少任何区间（同 span 既 restore 又 omit），不享受「恢复到输入上限以内」豁免，仍要求 `after < before`。
- **证据尾护栏**：受保护尾部从「最后一条已提交消息」向前扩到本轮最近 3 条 `tool_result`（估算 token 封顶 8000，最新一条必留，不越过本轮起点，也不扩进已省略区间）；一个保护单元 = 调用 + 它的结果。
- 策划子流程只读：只能用 `Read` / `Grep` 访问 `session://current*`（`/turns`、`/message/<idx>`、`/plan`），复用主会话请求前缀以对齐缓存；其请求写入父会话 `usage.jsonl`（`UsageKind::SubAgent`）并归并进父 `stats.json`。
- 视图自描述：frozen header 标注 `view: N messages, ~X tokens (~P% of limit)`（估算）；被省略区间在原位留 `[... omitted msgs [#s,#e) (N messages: ...) ...]` 标记，区间一律半开 `[#s,#e)`，长列表折叠为 `N spans ([#first,#last))`；原文经 `session://current/message/<idx>` 读取，干净投影经 `session://current/turns` 读取。
- 工具结果为 `Projection updated (gen=N, est. A -> B tokens, omitted ...)` / `Projection unchanged: <reason>` / `Projection skipped: ...`；中断记 `Interrupted`，失败记 `Failed`。事件 `EventLog::ContextProjection` 记录 `trigger`、`outcome`、`view_generation`、`before_tokens` / `after_tokens`、`omitted_ranges`、`curator_session_id` 与 `duration_ms`。
- 设计思想与同摘要压缩的分工见[选择投影：投影而非改写](../concepts/context-projection.md)。

## 工具事实权威表（Q11）

同一事实只有一个权威声明点；新增工具按表中位置填写，不做代码生成：

| 事实 | 权威来源 | 校验 |
|---|---|---|
| 工具名、模型可见 schema、顺序 | `assets/tools.json` | catalog 加载时与 executor 1:1 校验：schema 重复、缺少 executor、executor 缺少 schema、feature 声明指向未知工具均报错 |
| approval tier、结果类型、mutating、spawns_sub_agent、storm 豁免、explicit-only | 各工具 `ToolExec::metadata()`（一个工具一处） | `resolve_tool_runtime`/approval 与 surface 测试 |
| 执行绑定 | `tool_registry()` | catalog 加载时建立 name → executor 映射 |
| 功能门控 | `FEATURE_GATED_TOOLS`（含 explicit-only 标记） | 未编译时激活方式与编译期 metadata 声明一致 |
| 参数与行为说明 | 本文档（非规范性） | `additionalProperties:false` 与 serde 字段一致性测试 |

结论：运行时事实已单源（metadata），schema/顺序单源（JSON），二者在 catalog 汇合校验；本轮只消除 `PythonSandbox` 的名称特判（改由声明携带 explicit-only），不引入 ToolSpec 或生成流水线。

## GoalRead、GoalDraft 与 GoalReview

GoalRead 默认启用，无必填参数，读取完整当前契约或待确认草案；超长结果仍走 artifact 输出保护。GoalDraft 默认在主代理可用，只替换未确认 proposal，要求精确 draft_id/revision；原始请求、验收方式与预算由宿主拥有，模型没有确认入口。

GoalReview 固定在主代理的默认工具面中，只有宿主 agent 的候选绑定提交轮能成功调用，审核子代理没有该工具。只读审核者自然返回描述性报告，宿主 agent 根据报告统一提交 decision（continue/complete/blocked）、summary 和未完成时的 next_step；仅 blocked 提供 blocker 依赖说明，可选 remaining_requirements；runtime 自动绑定候选、报告与证据，不要求模型复制身份或逐项审核表；已解码的结论校验拒绝会返回具体工具失败供同轮纠正，不计入通用格式恢复窗口。执行者正常结束后由 runtime 调度这两步，不需调用 GoalReport。显式工具白名单须包含 GoalReview；缺失时确认或恢复执行被拒绝。catalog 只包含 GoalRead、GoalDraft 与 GoalReview；GoalReport 不是可用工具。完整字段与验收规则由 [Goal 契约](goals.md) 定义。
