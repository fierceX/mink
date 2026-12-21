# 升级到 1.0

> 适用版本：`v1.0.0-rc.1`

本页说明 1.0 RC 的版本线边界、破坏性变更，以及将历史 v1 会话离线迁移至 SessionFormat v2 的完整步骤。

## 版本线策略

`v1.0.0-rc.1` 同步推进核心运行时 **`mink-core`**、应用线 **`mink-cli`、`mink-server`（含内嵌 Web 工作台）** 与 Python SDK **`mink-agent`**；内部互控包保持原版本号，Rust 扩展库按独立 SemVer 配套升级：

| 发布线 | 包含组件 | 1.0 RC 状态 |
|---|---|---|
| 核心运行时（crates.io `core-v*`） | `mink-core`（库名 `mink`） | 推进至 `1.0.0-rc.1` |
| 应用线（GitHub Releases `v*`） | `mink-cli`、`mink-server`、内嵌 `apps/web` | 同步推进至 `1.0.0-rc.1` |
| 内部互控包（`publish = false`） | `mink-peer` (`0.15.0`)、`mink-relay` (`0.15.0`) | 保持 `0.15.0` |
| Rust 扩展库（crates.io） | `mink-config` (`0.1.1`)、`mink-rim` (`0.4.0`)、`mink-goal` (`0.4.0`)、`mink-mcp` (`0.4.0`)、`mink-trace` (`0.1.3`)、`mink-dag` (`0.2.0`) | 独立 SemVer，与 `mink-core` `1.0.0-rc.1` 配套升级 |
| Python SDK（PyPI `py-v*`） | `mink-agent` | 推进至 `1.0.0-rc.1`（预发布，`pip install --pre mink-agent`） |

下游同时依赖 `mink-core` 与扩展库时，请使用上表所列的扩展库版本；旧的 `mink-rim` / `mink-goal` / `mink-mcp` 0.3.0、`mink-trace` 0.1.2、`mink-dag` 0.1.0 仍要求 `mink-core` `0.14`，与 `1.0.0-rc.1` 混用会被 Cargo 解析出两份不兼容的 Core；`mink-config` 0.1.0 缺少 `mink-core` 启用 `config-file` 时需要的 `sanitize_project_config`，需升级到 0.1.1。已有 `Cargo.lock` 若仍锁定 `mink-config` 0.1.0，可执行 `cargo update -p mink-config` 刷新。

## 关键破坏性变更

1. **会话存储升级至 SessionFormat v2**
   - 所有可写会话目录必须包含 `session-format.json`（`{"version":2,"required_features":[]}`），且 `conversation.jsonl` 每条消息均须携带持久化地址 `_mink.turn_seq` 与 `_mink.step_seq`。
   - 终端、Web 与运行时列表会忽略旧版 v1 会话；按 ID 或别名直接打开 v1 目录将返回格式不兼容错误。
   - 不再续写的历史 v1 目录可直接保留供 `mink-trace` 只读导出分析。
2. **`mink-core` 公开 API 收口**
   - 移除未稳定的公开 trait `ResourceHandler`、构建方法 `with_resource_handler` 及 `mink-core` 的公开 `web-api` feature（Web API 由 `mink-server` 独立承载）。内置 `artifact://`、`rule://`、`skill://`、`session://` 协议保持不变。
3. **Python PTC 最低解释器版本**
   - 宿主子进程 PTC（`RunCode`）要求 **Python ≥ 3.10**，低于 3.10 在校验和启动阶段直接报错并输出诊断。
4. **Linux 沙箱命名空间要求**
   - Linux 内置 OS 沙箱依赖 `bubblewrap`（`bwrap`）与非特权 user namespace。Ubuntu 24.04+ 默认 AppArmor 策略可能限制非特权 userns，配置方法见[安全边界与故障排查](../guides/security-and-ops.md)。

## 离线迁移 v1 会话到 v2

仓库提供幂等、原子化的离线迁移脚本 `scripts/migrate_sessions_v1_to_v2.py`。迁移前请停止所有正在写入目标目录的 `mink` 与 `mink-server` 进程。

### 第一步：Dry-run 预检

默认模式仅扫描并校验，不修改任何磁盘文件：

```bash
python3 scripts/migrate_sessions_v1_to_v2.py ~/.mink/projects
```

脚本逐一检查目录结构、消息地址、工具调用配对、`context-state.json` 合法性与子代理会话，并报告每条目录的升级状态。

### 第二步：带备份执行迁移

确认预检结果后，通过 `--apply` 写入升级，并强烈建议使用 `--backup-dir` 保留原始 v1 副本：

```bash
python3 scripts/migrate_sessions_v1_to_v2.py ~/.mink/projects \
  --apply --backup-dir /tmp/mink-v1-backup
```

迁移过程遵循以下安全保障：
- **先子后父**：先迁移全部 `subagents/*`，全部通过后再升级父会话，避免出现 v2 父会话下挂 v1 子会话的半状态。
- **先持锁再校验**：获取 `session.lock` 排他锁后校验文件与符号链接，避免并发写入与 TOCTOU。
- **原子落盘**：临时文件写入 + 父目录 `fsync` 原子替换，确认数据落盘后最后写入 `session-format.json`。
- **可安全重跑**：中途失败重跑不会用半改写文件覆盖 `--backup-dir` 中已保存的原始 v1 备份。

### 第三步：离线完整性复核

迁移完成后，对关键会话执行只读完整性检查：

```bash
mink session check my-session
```

返回 `ok`（退出码 `0`）表示该会话可安全恢复与续写。若报告 `corrupt` 或 `needs_review`，请保留备份并在副本上排查，切勿手工伪造 `session-format.json`。

## 升级后验收清单

- 运行 `mink --list-sessions`，确认迁移后的历史会话已重新出现。
- 若使用 `mink-server`，重启服务后在 Web 工作台打开历史会话，确认对话流与工具卡片正常加载。
- 若使用多端互控，确认配对双端同步升级并重启服务，详见[多端互控与中继](../surfaces/peers.md)。
