# Web 与官网维护

> 更新日期：2026-12-17

仅供仓库维护，不进入官网发布产物。

## Web 工作台架构与交互

`mink-server` 唯一嵌入的前端为 `apps/web`（React 18 + Vite + TypeScript）。初期视觉原语与部分布局样式拷贝自外部参考快照并由 Mink 独立演进，来源与 MIT 许可清单见 `apps/web/THIRD_PARTY_NOTICES.md`。

### 数据流、会话身份与并发防护

- **纯投影管线**：`REST / SSE` → `src/data`（`reducer`、`toolFormat`、`transcriptProjection`、`sse`，供工作台与单测共用）→ 会话视图 hook → 展示组件。服务端 `Projection` 是可重建只读镜像（启动读 `SessionReader`，运行中消费可靠 `AgentEventStream`），快照与广播订阅在同一发布锁下建立，锁序固定为 `state → projection`，避免刷新/重连与 `interrupt`/`close` 形成等待环。
- **持久输入与附件**：Core 的 `session/input.rs` 持有 session 唯一 `InputInbox`；`AgentRuntimeHandle::stream_input` 为新任务返回 `(InputReceipt, Some(AgentEventStream))`，为运行中引导或重复提交返回回执与 `None`；`session/attachments.rs` 为 CLI/TUI/Web 共享的内容寻址附件存储。
- **会话身份与版本守卫**：所有异步完成（发送、引导、模型查询与切换、详情、分页、斜杠命令）均按完整身份 `(project_key, session_id)` 与发起期版本（视图 epoch、runtime `generation`、`turn_id` 或单调 request revision）校验，过期回执绝不写入当前视图。
- **草稿、Compose 与幂等重试**：草稿按完整会话身份在渲染期同步读取；未确定提交记录在 `mink.pending:<project>:<id>`，网络异常后保留原 `request_id`，先查回执再幂等重试，直到服务端明确受理或拒绝。新建对话的 `mink.compose:<cwd>`（含 `draftId`/`requestId`/正文）在首条消息答复时按**身份相等**结算（避免因提交时清空输入框而永不清理）；已创建会话后若用户又输入了新正文，则保留正文并分配新 `draftId`/`requestId`。
- **历史合并与目录轮询**：分页以投影中的 `messages` 为唯一已提交集合，按物理 `seq` 合并、去重、排序，迟到页携带身份与 `generation` 校验。页面可见且有运行任务时目录每 2s 对账，否则每 15s，隐藏时停止轮询；仅当前会话维持正文 SSE。

### 布局与交互约束

- **响应式三栏与导航**：桌面常驻项目导航、右侧按需打开详情（1024–1279px 开详情时隐藏导航，768–1023px 侧栏覆盖，手机详情全屏，使用 `100dvh` 与 safe-area）。URL 的 `session`/`project` 为刷新真相，根地址始终进入首页；切换、回首页或关闭浏览器仅断开 SSE 订阅，不发 `close`/`interrupt`。设置由顶栏菜单打开模态面板，与会话生命周期解耦。
- **阅读锚点、自动换行与手机阅读模式**：阅读位置按会话独立保存（消息 ID + 元素内偏移），分页前插与高度变化自动恢复锚点，仅明确提交或“返回最新内容”恢复跟随。`preferences.wrapText` 持久化并驱动 CSS 换行（默认开启），不改源文本与复制内容。`< 768px` 时外层用户向上滑动达 48px 可隐藏顶栏与输入区（下滑、轻点正文、恢复按钮或 Esc 重显），输入焦点、附件、待处理/失败回执与停止/恢复状态优先保持可见，内层滚动与流式增长不误触发。
- **工具卡、轮次选择与复制**：工具卡按真实参数展示命令、脚本、Replace/Hashline 编辑与 Plan/Todo 结构化 `ToolPresentation`（完整 JSON 保留在折叠入口）；轮次选择器为单列限高弹层（宽 ≤300px、高 ≤260px/40dvh）；`clipboard.ts` 优先 Clipboard API，降级至选区复制并在真实成功后提示，结束后恢复焦点与选区。

### 静态资源嵌入与测试

- **`build.rs` 嵌入**：默认在 `cargo build -p mink-server` 时执行 `npm run build`，将 `dist` 复制到 `OUT_DIR` 暂存并校验后生成 `assets.rs`（`include_bytes!` 清单，路径排序且转义一次）。构建或资产读取异常直接失败（仅 `MINK_SERVER_ALLOW_EMPTY_WEB=1` 允许生成空清单）；`rerun-if-changed` 追踪源码、锁文件与构建配置。开发时通过 `MINK_SERVER_DEV_WEB=<apps/web/dist>` 从磁盘热服务。
- **校验与 E2E**：

```bash
cd apps/web
npm run test && npm run typecheck && npm run build
npx playwright test
cargo test -p mink-core -p mink-cli -p mink-server
```

  Playwright 含两条车道：`fixtures`（dev server 专属设计核对页 `fixtures.html`/`table.html` 与整页视觉像素比对 `e2e/visual.spec.ts`，阈值 0.002）与 `live`（`e2e/global-setup.ts` 启动隔离临时 home、确定性模拟 provider 与刚构建的 `target/debug/mink-server`，覆盖 1440/1024/768/390/320px 及引导/续发/附件/分页；手机触摸使用 CDP `Input.dispatchTouchEvent`）。嵌入一致性另有 `crates/mink-server/tests/embedded_web.rs`、`scripts/verify-embedded-web.py` 与 `scripts/test_web_embed.py`。

## 官网与文档站

- **清单与阅读器**：`docs/manifest.json` 是公开文档唯一清单（控制分组导航、总览、上下篇与白名单），根 `CHANGELOG.md` 随组装复制到站点；`development/`、迁移记录与实验材料不进入发布产物。`docs/index.html` 提供官网与同页 Markdown 阅读器（`#docs/<path>#<anchor>` 路由、异步 fetch generation 去陈旧、`assets/docs-shared.js` 统一标题 ID 与链接解析、无外部 CDN）。旧锚点 `#replay`/`#guidance` 跳转至[会话、计划与多模态](../guides/collaboration.md)，`#usages`/`#features`/`#hmos`/`#home` 映射到对应章节。
- **首页结构与证据截图**：采用浅底黑灰主题，首屏为 CLI、Web、手机三张真实截图的层叠卡片，正文按 01 终端与 Web、02 嵌入、03 手机端、04 多端互控、05 长任务、06 轨迹、指标与快速开始组织（01/03/04 为粘滞舞台，左右交替，窄屏文上图下）。所有证据图均使用完整原始截图并由 CSS 控宽（`width: 100%; height: auto`）：`assets/cli/tui-full.png`、`assets/web/session-full.png`、`assets/hmos/` 五张手机图、`assets/trace/report.png`、`assets/topology/report.png` 及 `assets/peers/{pairing,devices,switcher-mobile}.png`。
- **多端互控截图采集**：同机启动两个隔离 `MINK_HOME` 的 `mink-server` 与一个自建 `mink-relay`（自签证书 + SPKI 钉扎），Playwright 驱动真实配对与切换，仅在浏览器网络层将演示地址与指纹脱敏为 `192.168.1.2`/`192.168.1.3`、`mink-laptop`、`wss://relay.example.com`（因单机拒绝指向本机网卡的对端，截图演示跨网中继路径，LAN 直连由正文说明）。
- **本地组装与验收**：

```bash
make docs-check
make docs-site
python3 -m http.server 8026 --bind 127.0.0.1 --directory target/docs-site
make docs-browser   # 需先在 8766 启动静态服务，覆盖 320/390/768/1024/1440 五档宽度
```

## 发布候选与 CI 验证

- **三线版本检查**：`python3 scripts/check-release.py --tag v1.0.0-rc.2` 校验 `v*` 应用线（`workspace.package.version`、`mink-cli`、`mink-server`、Web 的 `package.json` 与 `package-lock.json` 两处根版本、`docs/index.html` 与 `CHANGELOG.md`）、内部包（`mink-peer`、`mink-relay`、`mink-jail-exec` 独立 SemVer 与 `publish = false`）、`py-v*` Python SDK（`pyproject.toml`）、`core-v*`/`mink-*-v*` 七个 crates.io 库包、`mink-core` 文档安装示例版本、内部路径依赖的 SemVer 接受性、README/文档中的版本与安装示例，以及全部 12 个 workspace 包在 `Cargo.lock` 中的一致性。`python3 -m unittest discover -s scripts -p 'test_release.py'` 验证漂移与发布守卫。
- **CI 与触发规则**：`ci.yml` 仅执行验证与文档站部署：在 Rust 1.99 上跑 workspace/all-features、精简 runtime/`mink-core` `sdk-bin`、Web 单测/类型/隔离 E2E 及文档站五档宽度验收，推送 `main` 不触发发版。三条发版线由手动打 tag 触发：`v*`（`release-app.yml`）发 GitHub Release 二进制，`py-v*`（`release-python.yml`）发 PyPI wheel，`core-v*`/`mink-*-v*`（`release-crates.yml`）按拓扑顺序幂等发 crates.io。
- **Core 兼容性**　PR 与基线提交比较。手动运行 CI 时通过 `core_baseline` 选择已存在的 Core 标签，按 patch 级别核对公开 API。应用标签含预发布后缀时，GitHub Release 标为预发布。
- **任务冒烟**　CI 运行 `python3.12 scripts/smoke_agent.py`，只校验十题的正反样本，需要 rustc。macOS 本地经授权后可加 `--live <mink-core 路径> --output <新文件.jsonl>`，按用户配置的默认命名端点执行一组。每题独立目录，失败不重跑，报告不保存模型原文。中断题只汇总恢复后的用量，标记为 `partial`。环境阻塞与未覆盖均不能计为通过。
- **Wheel 与文档示例验证**：`scripts/verify-wheel.py` 在独立环境（GNU/macOS 原生、musl 用 Alpine 容器）核对 `mink-agent` 与内置 `mink-core` 版本并跑两轮本地 fixture 验证会话复用。`make docs-examples` 校验 Python 语法、SDK/TOML/CLI 示例、Hashline/Replace 工具 JSON schema（经 `PostInitHook` 导出真实 schema 核对）并编译完整 Rust 示例。
