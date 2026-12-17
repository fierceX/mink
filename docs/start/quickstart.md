# 快速开始

> 适用版本：`v1.0.0-rc.1`

五分钟内安装 Mink、配置模型，并在终端或 Web 工作台完成第一个真实任务。

前置条件：
- 从源码构建需要 **Rust 1.99+**；构建含内嵌前端的 `mink-server` 还需 **Node.js ≥ 22.22.2** 与 npm。
- 可访问的 DeepSeek 或 OpenAI-compatible 模型端点与 API key。
- 从旧版本升级的用户请先阅读[升级到 1.0](upgrading.md)完成 SessionFormat v2 会话迁移。

## 安装

推荐直接从 [GitHub Releases](https://github.com/fierceX/mink/releases) 下载对应平台的 `mink`（终端）与 `mink-server`（Web 工作台）二进制。

也可从源码构建：

```bash
git clone https://github.com/fierceX/mink.git
cd mink
cargo build --release -p mink-cli
export PATH="$PWD/target/release:$PATH"
```

执行 `mink --help` 验证安装。`mink-cli` 与 `mink-server` 为应用线内部包，不发布到 crates.io，不使用 `cargo install mink-cli`。

## 配置模型

最简方式是在当前 shell 导出 `DEEPSEEK_API_KEY`，直接配合内置别名 `flash` 启动（切勿将密钥写入代码仓库）：

```bash
export DEEPSEEK_API_KEY="sk-your-key"
```

如需长期配置自定义端点或多模型切换，在 `~/.minkrc` 中声明 `[provider]` 或命名端点 `[providers.<name>]`。也可以用 `--config` 在命令行传入一段内联 TOML 文本（注意：`--config` 接收的是 TOML 文本而非文件路径）：

```bash
mink --base-url https://your-provider.example/v1 --model your-model \
  --config '[context]
max_context = "64K"
context_reserve_tokens = 12000' -i
```

模型真实上下文窗口请按 provider 规格填写。完整参数与优先级见[配置参考](../reference/configuration.md)。

## 在终端完成首个任务

进入项目目录，先用只读工具白名单发起一次命名会话：

```bash
cd /path/to/your/project
mink -m flash --session first-look --enabled-tools Read,Glob,Grep \
  "先读取 README 和目录结构，用中文说明这个项目如何运行，列出你实际查看的文件。"
```

模型会调用 `Glob` / `Read` 核查真实文件并返回入口说明与文件清单。若密钥缺失或端点不可达，进程会直接返回明确错误。

## 续接会话与启动 TUI

使用同一会话名进入全屏交互界面，或用 `--continue` 恢复最近一次会话：

```bash
mink -m flash --session first-look --tui
mink -m flash --continue --tui
```

任务执行期间输入框保持可编辑，可直接回车提交运行中引导。详细快捷键与界面模式见[终端与 TUI](../surfaces/terminal.md)与[会话、计划与多模态](../guides/collaboration.md)。

## 启动 Web 工作台

若希望在浏览器中管理会话、预览文件、查看轨迹瀑布图或启用多端互控，构建并启动 `mink-server`（与终端共享同一 `~/.mink/projects` 会话目录）：

```bash
npm ci --prefix apps/web
cargo build --release -p mink-server
./target/release/mink-server
```

打开 `http://localhost:8765` 即可接力已有会话或创建新任务。详见[Web 工作台](../surfaces/web.md)与[多端互控与中继](../surfaces/peers.md)。
