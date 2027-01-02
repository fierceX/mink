# Web 工作台

> 适用版本：`v1.0.0-rc.3`

`mink-server` 是单二进制 Web 工作区服务器（REST + SSE + 内嵌 `apps/web` 前端），与终端 `mink` 共用同一 `~/.mink/projects` 会话目录，可在终端与浏览器之间无缝接力同一会话。

## 构建与启动

源码构建需要 **Rust 1.99+** 与 **Node.js ≥ 22.22.2**（npm）。先安装前端依赖，`build.rs` 会在构建 `mink-server` 时自动打包并嵌入前端产物：

```bash
npm ci --prefix apps/web
cargo build --release -p mink-server
./target/release/mink-server              # 默认监听 127.0.0.1:8765，读取 ~/.minkrc
```

常用启动方式：

```bash
MINK_SERVER_PORT=9000 ./target/release/mink-server
./target/release/mink-server path/to/mink-server.toml
MINK_SERVER_DEV_WEB=apps/web/dist ./target/debug/mink-server   # 前端开发热迭代
```

- 配置文件为唯一可选位置参数；文件不存在、内容非法或传入未知选项时拒绝启动。
- 配置优先级：环境变量 > `mink-server.toml` > 项目 `<cwd>/.minkrc` > 用户 `~/.minkrc` > 默认值。
- 常用环境变量：`MINK_SERVER_HOST`、`MINK_SERVER_PORT`、`MINK_HOME`、`MODEL`、`MINK_SERVER_MAX_RUNNING`、`MINK_SERVER_TURN_TIMEOUT`、`MINK_SERVER_ALLOWED_HOSTS`、`MINK_SERVER_DEV_WEB`。
- 全局 `max_running` 由唯一容量账本约束所有新 turn 与目标驱动；同一运行 turn 的运行中引导与幂等重发不占新名额。

启动后访问 `http://localhost:8765`。完整接口定义见[HTTP 与 SSE API](../reference/http-api.md)。

## 项目、会话目录与路由

- **直达路由**：根路径进入首页；选中会话后 URL 携带 `session` / `project`，刷新直接恢复该会话而不闪回首页，无效链接回退首页并说明原因。
- **新建项目与延迟建会**：「新建项目」支持选择本机服务端工作目录（移动端支持新建目录），或切换至「远端设备」绑定已授权的远端共享目录（Mode B，会话与模型留在当前端、工具与文件执行发往目标设备；控制远端设备 `?peer=` 时自动隐藏远端 Tab 防多跳）。点击 ➕ 或「新建任务」进入空白新对话，**首次发送文字消息时才在服务端创建会话**并生成标题。切换会话、返回首页或关闭浏览器均不会中断后台运行中的任务。
- **范围搜索**：目录自动过滤普通子代理与信号恢复子代理。搜索支持按「全部 / 项目名称 / 会话名称 / 项目路径」切换，仅匹配标题、别名、ID 与路径，不全文检索正文。

## 对话流、引导与快捷面板

- **分页加载与阅读保护**：首屏快照默认拉取最近 4 个完整轮次（上限 256 KiB），更早历史通过「加载更早的轮次」按批加载（每批 20 轮、上限 512 KiB）。翻看历史不会被新消息拉回底部；默认开启自动换行，关闭后代码块、表格与工具输出支持局部横向滚动。
- **运行中引导与断线恢复**：执行期间输入框保持可编辑，发送按钮切换为「提交引导」，回执依次展示持久接收与上下文交接。未应用的引导在停止后可编辑、撤回或续发。临时断线自动重连；连接彻底断开时点击顶栏状态按钮即可重开 runtime 并同步权威快照，无需刷新页面。
- **会话级草稿与幂等提交**：草稿正文、所选端点/模型与附件按会话独立保存；待确认提交复用稳定 `request_id` 幂等重试。
- **斜杠命令与快捷键**：
  - 以 `/` 开头进入斜杠命令模式（与终端共享契约），支持 `Tab` 补全、`Enter` 执行、`Esc` 退出，支持 `/goal`、`/goals`、`/model`、`/compact`、`/details`、`/web-search`、`/web-fetch` 等。
  - 点击「+」打开命令菜单；`Cmd/Ctrl+K` 打开全局命令面板；`Cmd/Ctrl+B` 切换侧栏。
  - 桌面端 `Enter` / `Cmd+Enter` / `Ctrl+Enter` 发送、`Shift+Enter` 换行；移动端 `Enter` 换行、按钮发送。

## 模型、端点与联网设置

- 在「设置 → 模型服务」可按用户级（`~/.minkrc`）或工作区级（`<cwd>/.minkrc`）管理模型配置；保存用户级配置后服务端热重载并立即对新会话生效。声明了[命名 Provider](../reference/configuration.md#命名-provider) 时，设置页自动切换为多端点列表管理。
- 任务空闲时可在输入区直接切换端点或模型（运行期间锁定）；空白新对话可预先选好端点与模型，首条消息发送前自动应用。
- 服务端配置[网页搜索与读取](../reference/configuration.md#网页搜索与读取)后，可使用 `/web-search` 与 `/web-fetch`，或在支持原生联网的模型上展示来源引用。

## 详情面板、文件预览与轨迹视图

右侧详情面板提供五个页签：**任务（Plan/Todo）**、**目标（Goal）**、**文件**、**输出（Artifact）**与**诊断**。

- **实时文件预览与多根挂载切换**：切回面板或本轮工具写入后静默刷新文件树；若会话通过顶栏 `+ 挂载目录` 挂载了其他设备的共享目录（Session Mounts），右侧文件页签提供根目录选择器在 `local` 与各挂载点之间切换（各自独立缓存，卸载自动回退 `local`）。除代码与 Markdown 外，原生预览图片（含 SVG）、音视频与内置 WebAssembly PDF 阅读器（支持缩放、翻页、搜索与选字），本机桌面端支持「在文件管理器中显示」，远端与未知二进制提供下载入口。
- **工具卡片与诊断**：工具卡片默认折叠思考与大段正文，展开查看命令、并排 diff（移动端纵向）、Plan/Todo 变更与原始 JSON。诊断页与 TUI 状态栏口径一致。
- **轨迹（Trajectory）视图**：从顶栏或投影边界卡打开，查看整树汇总、逐轮区间瀑布图并一键跳转至对应对话轮次；桌面端支持导出 CSP 隔离的单文件 HTML 报告（离线导出见[Trace 与可观测性](../guides/observability.md)）。
- **目标工作台**：输入 `/goal <请求>` 后在「目标」页签审阅、修改并确认草案，清晰区分独立审核阶段、检查器（`MINK_GOAL_CHECK`）与人工批准门槛；所有状态变更均按 `goal_id` + `revision` CAS 校验（过期返回 `409` 并自动刷新）。服务重启后的 active goal 需点击「恢复」继续。详见[跨轮目标与 DAG 编排](../guides/autonomy.md)。

## 图片上传、移动端与设备互控

- **图片上传**：支持选择、粘贴或拖放 PNG / JPEG / GIF / WebP（最多 8 张，受会话能力交集与 16 MiB 上限约束）。已创建会话可单独发图；空白新对话首条消息必须包含文字，未发送附件仅存内存。详见[会话、计划与多模态](../guides/collaboration.md)。
- **移动端阅读**：窄屏向上阅读滚动时自动收起顶栏与输入区，下滑、轻点正文或点角落按钮恢复；运行中、输入聚焦、含附件或错误提示时锁定操作栏。
- **设备互控、通知与动态挂载**：`mink-server` 默认内置局域网发现与多组自建中继互控（提供独立全列中继管理页 `?view=relays` 与跨设备聚合通知中心）；支持整机切换（Mode A）、按目录远程执行（Mode B）与单会话多端动态挂载（顶栏 Mount Chips 与 `+ 挂载目录` 弹窗，控制远端会话时可一键将当前设备目录临时共享并挂入远端会话，卸载可一键收回）。详见[多端互控与中继](peers.md)。

前端浏览器验收测试：

```bash
cd apps/web && npx playwright test
```
