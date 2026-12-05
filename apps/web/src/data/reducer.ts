// 事件 → 状态 纯函数 reducer。
// 历史重放与 SSE 实时共用；不可变更新，便于测试与 Vue 3 响应式渲染。

import type { RawEvent, SessionState, ToolItem, TranscriptItem, TranscriptKey } from "./types";
import { emptySession } from "./types";
import { projectionOf } from "./projections";
import {
  extractArtifact,
  formatSignal,
  isWebTool,
  kindBadge,
  resultViewKind,
  stripAnsi,
  toolColor,
  toolSummary,
} from "./toolFormat";

/** 追加或合并流式块（thinking/text 同段连续追加）。
 * key 必须保留（合并时沿用原 key，新块用事件 seq）——懒加载依赖首项 key。 */
function appendStream(
  items: TranscriptItem[],
  kind: "thinking" | "text",
  content: string,
  seq?: unknown,
): TranscriptItem[] {
  const last = items[items.length - 1];
  if (last && last.kind === kind && !String(last.key).startsWith("message:") && !String(seq).startsWith("message:")) {
    const updated = { ...last, text: last.text + content };
    return [...items.slice(0, -1), updated];
  }
  const item = kind === "thinking" ? { kind, text: content } : { kind, text: content };
  return [...items, { ...item, key: seq as TranscriptKey }];
}

/** 查找等待结果的工具项（最近未填充的 tool item） */
function lastPendingTool(items: TranscriptItem[], toolUseId?: string): number {
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i];
    if (item.kind === "tool") {
      if (toolUseId && item.id !== toolUseId) continue;
      if (item.result === undefined) return i;
      if (!toolUseId) return -1;
    }
    // 遇到用户消息或结果已填充的边界：停止回溯
    if (item.kind === "user" || (item.kind === "tool" && item.result !== undefined && !toolUseId)) {
      break;
    }
  }
  return -1;
}

/** 给 item 附加稳定 key（事件 seq，用于懒加载前插时的 each key） */
function withKey<T extends object>(item: T, raw: RawEvent): T & { key: TranscriptKey } {
  return { ...item, key: eventKey(raw) };
}

function eventKey(raw: RawEvent): TranscriptKey {
  if (typeof raw.key === "string") return raw.key as TranscriptKey;
  return raw.stream_sequence == null
    ? Number(raw.seq ?? 0)
    : (raw.generation ? `live:${raw.generation}:${Number(raw.stream_sequence)}` : `live:${Number(raw.stream_sequence)}`) as TranscriptKey;
}

function eventSequence(raw: RawEvent): number {
  return Number(raw.stream_sequence ?? raw.seq ?? 0);
}

/** 前插一批更早的事件（懒加载）：新批用空会话独立 reduce（避免与旧 items
 * 流式合并导致 addedCount=0/顺序颠倒），再整体拼接头部。 */
export function prependEvents(state: SessionState, raws: RawEvent[]): SessionState {
  let batch = emptySession(state.sessionId, state.title);
  let firstSeq = 0;
  for (const raw of raws) {
    if (!firstSeq) firstSeq = Number(raw.seq ?? 0);
    batch = reduceEvent(batch, raw);
  }
  return {
    ...state,
    items: [...batch.items, ...state.items],
    // Records only: a divider's position comes from its conversation seq, which
    // a later rebuild re-derives (this legacy path has no row window to walk).
    projections: [...batch.projections, ...state.projections]
      .filter((record, index, all) => all.findIndex(other => other.id === record.id) === index),
    lastSeq: Math.max(state.lastSeq, firstSeq),
  };
}

/** Cached O(1) lookup index per immutable `seenTurnEvents` array snapshot. */
const seenIndexCache = new WeakMap<readonly string[], Set<string>>();

function hasSeenEvent(seen: readonly string[], key: string): boolean {
  let index = seenIndexCache.get(seen);
  if (index === undefined) {
    index = new Set(seen);
    seenIndexCache.set(seen, index);
  }
  return index.has(key);
}

/** 单一入口：处理一个原始事件，返回新状态 */
export function reduceEvent(state: SessionState, raw: RawEvent): SessionState {
  const turnId = typeof raw.turn_id === "string" ? raw.turn_id : undefined;
  const coreSequence = typeof raw.sequence === "number" ? raw.sequence : undefined;
  const dedupeKey = turnId != null && coreSequence != null ? `${turnId}:${coreSequence}` : undefined;
  if (dedupeKey !== undefined && hasSeenEvent(state.seenTurnEvents, dedupeKey)) {
    return state;
  }
  const seenTurnEvents = dedupeKey
    ? [...state.seenTurnEvents, dedupeKey].slice(-4096)
    : state.seenTurnEvents;
  const next: SessionState = {
    ...state,
    lastSeq: Math.max(state.lastSeq, eventSequence(raw)),
    lastTurnId: turnId ?? state.lastTurnId,
    lastCoreSequence: coreSequence ?? state.lastCoreSequence,
    seenTurnEvents,
    items: state.items,
  };

  if (["thinking","text","tool_call","tool_result","turn_started","turn_final","retry","sub_agent_status","sub_agent_output","context_compact","compact"].includes(raw.type)) next.waitElapsedSecs = null;
  switch (raw.type) {
    case "user_input":
      next.items = [...next.items, withKey({ kind: "user", text: String(raw.content ?? ""), inputId: raw.input_id as string | undefined, turnId: raw.turn_id as string | undefined, guidance: raw.guidance === true, attachmentIds: raw.attachment_ids as string[] | undefined }, raw)];
      break;

    case "internal_message":
      next.items = [...next.items, withKey({ kind: "system", text: String(raw.content ?? "") }, raw)];
      break;

    // A goal boundary: core tagged it, so it renders as a card instead of the
    // sentence the model reads.
    case "goal_message":
      next.items = [...next.items, withKey({ kind: "goal_message", goal: raw.goal as never }, raw)];
      break;

    case "thinking":
      next.workState = "thinking";
      next.items = appendStream(next.items, "thinking", String(raw.content ?? ""), eventKey(raw));
      break;

    case "text":
      next.workState = "generating";
      next.items = Array.isArray(raw.citations) && raw.citations.length > 0
        ? [...next.items, withKey({ kind: "text", text: String(raw.content ?? ""), citations: raw.citations }, raw)]
        : appendStream(next.items, "text", String(raw.content ?? ""), eventKey(raw));
      break;

    case "tool_call": {
      next.workState = "tool";
      const id = String(raw.id ?? "");
      const name = String(raw.name ?? "tool");
      // AgentEvent 流（实时）的 ToolCall 只有 name+summary（无 input）；
      // conversation 历史有完整 input。summary 优先用 raw.summary，
      // input 缺失时用 summary 兜底（调用区不显示 "{}"）。
      const summary = raw.summary ? String(raw.summary) : toolSummary(name, raw.input);
      const item: ToolItem = {
        kind: "tool",
        id,
        name,
        color: toolColor(name),
        view: resultViewKind(name),
        summary,
        input:
          typeof raw.input === "string"
            ? raw.input
            : raw.input
              ? JSON.stringify(raw.input, null, 2)
              : summary,
        key: eventKey(raw),
      };
      next.items = [...next.items, item];
      break;
    }

    case "tool_result": {
      next.workState = "waiting";
      // Realtime AgentEvent always carries tool_use_id. Only legacy conversation
      // replay may omit it and fall back to the nearest pending tool.
      const liveRequired = ["tool_use_id", "tool_name", "presentation", "artifacts", "status", "exit_code", "result_kind"];
      if (raw.stream_sequence != null && liveRequired.some((field) => !Object.hasOwn(raw, field))) break;
      if (raw.stream_sequence != null && raw.tool_use_id == null) break;
      const subAgent = raw.sub_agent as Record<string, unknown> | undefined;
      if (subAgent !== undefined && typeof subAgent.session_id === "string") {
        const sid = subAgent.session_id;
        const at = next.items.findIndex((entry) => entry.kind === "sub_agent" && entry.sessionId === sid);
        const patch = {
          status: String(subAgent.status ?? "ok"),
          label: typeof subAgent.label === "string" && subAgent.label !== "" ? subAgent.label : undefined,
          stopReason: typeof subAgent.stop_reason === "string" && subAgent.stop_reason !== "" ? subAgent.stop_reason : undefined,
          inTokens: Number(subAgent.input_tokens ?? 0),
          outTokens: Number(subAgent.output_tokens ?? 0),
        };
        if (at < 0) {
          next.items = [...next.items, { kind: "sub_agent" as const, sessionId: sid, thinking: "", text: "", ...patch }];
        } else if (next.items[at].kind === "sub_agent") {
          const prior = next.items[at];
          next.items = [
            ...next.items.slice(0, at),
            { ...prior, ...patch, label: patch.label ?? prior.label, stopReason: patch.stopReason ?? prior.stopReason },
            ...next.items.slice(at + 1),
          ];
        }
      }
      const toolUseId = raw.tool_use_id == null ? undefined : String(raw.tool_use_id);
      const idx = lastPendingTool(next.items, toolUseId);
      if (idx < 0) break;
      const item = next.items[idx] as ToolItem;
      const toolName = raw.tool_name == null ? item.name : String(raw.tool_name);
      const content = stripAnsi(String(raw.content ?? ""));
      const status = raw.status as Record<string, unknown> | undefined;
      const succeeded = status ? status.state === "succeeded" : typeof raw.success === "boolean" ? raw.success : undefined;
      const artifacts = Array.isArray(raw.artifacts) ? raw.artifacts : undefined;
      const webArtifact = artifacts?.find(artifact => typeof artifact?.id === "string")?.id;
      const updated: ToolItem = {
        ...item,
        name: toolName,
        result: content,
        resultKind: kindBadge(String(raw.result_kind ?? ""), toolName),
        rawResultKind: raw.result_kind == null ? undefined : String(raw.result_kind),
        success: succeeded,
        exitCode: typeof raw.exit_code === "number" ? raw.exit_code : raw.exit_code === null ? null : undefined,
        artifact: isWebTool(toolName) ? webArtifact : extractArtifact(content),
        failed: succeeded === false,
        presentation: raw.presentation,
        artifacts,
      };
      next.items = [...next.items.slice(0, idx), updated, ...next.items.slice(idx + 1)];
      break;
    }

    case "context_projection": {
      // A committed compaction is a view event: the record positions the
      // divider, and a rebuild re-derives it from the same conversation seq.
      const record = projectionOf(raw);
      if (record !== null && !next.projections.some(entry => entry.id === record.id)) {
        next.projections = [...next.projections, record];
      }
      break;
    }

    case "turn_started":
      next.activeSubAgents = [];
      next.workState = "waiting";
      next.running = true;
      break;

    case "title_update": {
      // 轮结束权威统计：覆盖（非累计）——与 usage 事件增量语义区分
      next.model = String(raw.model ?? state.model);
      const stats = (raw.stats ?? {}) as Record<string, unknown>;
      if (typeof stats.total_input_tokens === "number") next.tokensIn = stats.total_input_tokens;
      if (typeof stats.total_output_tokens === "number") next.tokensOut = stats.total_output_tokens;
      if (typeof stats.total_cache_read_tokens === "number") next.cacheReadTokens = stats.total_cache_read_tokens;
      if (typeof stats.total_cache_creation_tokens === "number") next.cacheCreationTokens = stats.total_cache_creation_tokens;
      if (typeof stats.current_turn_count === "number") next.turnCount = stats.current_turn_count;
      if (typeof stats.agent_request_count === "number") next.requestCount = stats.agent_request_count;
      if (typeof stats.current_context_tokens === "number") next.contextTokens = stats.current_context_tokens;
      if (typeof stats.max_context_tokens === "number") { next.maxContextTokens = stats.max_context_tokens; next.contextLimitKnown = true; }
      if (typeof stats.belief === "number") next.belief = stats.belief;
      break;
    }

    case "stop":
      // Stop records why generation ended. Final owns authoritative runtime state.
      next.items = [
        ...next.items,
        withKey({
          kind: "system",
          separator: true,
          text: raw.reason === "interrupted" ? "— 已中断 —" : "— turn 结束 —",
        }, raw),
      ];
      break;

    case "turn_final": {
      const outcome = (raw.outcome ?? {}) as Record<string, unknown>;
      const error = typeof outcome.error === "string" ? outcome.error : undefined;
      next.activeSubAgents = [];
      next.workState = "idle";
      next.running = false;
      if (error) {
        next.workState = outcome.status === "interrupted" ? "idle" : "error";
        next.items = [...next.items, withKey({ kind: "error", text: error }, raw)];
      }
      break;
    }

    case "turn_error":
      next.workState = "error";
      next.items = [...next.items, withKey({ kind: "error", text: String(raw.error ?? "turn 失败") }, raw)];
      break;

    case "error":
      next.items = [...next.items, withKey({ kind: "error", text: String(raw.message ?? "error") }, raw)];
      break;

    case "usage":
      next.tokensIn = (next.tokensIn ?? 0) + Number(raw.input_tokens ?? 0);
      next.tokensOut = (next.tokensOut ?? 0) + Number(raw.output_tokens ?? 0);
      next.cacheReadTokens = (next.cacheReadTokens ?? 0) + Number(raw.cache_read_input_tokens ?? 0);
      if (raw.cache_creation_input_tokens != null) next.cacheCreationTokens = (next.cacheCreationTokens ?? 0) + Number(raw.cache_creation_input_tokens);
      if (raw.context_tokens != null) next.contextTokens = Number(raw.context_tokens);
      if (raw.max_context != null) { next.maxContextTokens = Number(raw.max_context); next.contextLimitKnown = true; }
      break;

    case "signal":
      next.items = [...next.items, withKey({ kind: "signal", text: formatSignal(raw) }, raw)];
      break;

    case "info": {
      const message = String(raw.message ?? "");
      const heartbeat = message.startsWith("Waiting for model response...") ? message.match(/elapsed=(\d+)/) : null;
      if (heartbeat) next.waitElapsedSecs = Number(heartbeat[1]);
      else if (message === "Compressing...") { next.workState = "compacting"; next.waitElapsedSecs = null; }
      break;
    }
    case "context_compact":
    case "compact":
      next.workState = "compacting";
      next.items = [...next.items, withKey({ kind: "system", text: "上下文压缩" }, raw)];
      break;

    case "retry":
      next.workState = "waiting";
      next.items = [...next.items, withKey({ kind: "system", text: "重试中…", separator: true }, raw)];
      break;

    case "sub_agent_status": {
      const sessionId = String(raw.session_id ?? "");
      if (["launched","running"].includes(String(raw.status))) next.activeSubAgents = [...new Set([...state.activeSubAgents,sessionId])];
      else if (["ok","failed","timed_out","cancelled","channel_closed"].includes(String(raw.status))) next.activeSubAgents = state.activeSubAgents.filter(id => id !== sessionId);
      next.workState = next.activeSubAgents.length ? "sub-agent" : "waiting";
      const idx = next.items.findIndex((item) => item.kind === "sub_agent" && item.sessionId === sessionId);
      const status = String(raw.status ?? "");
      const inTokens = Number(raw.in_tokens ?? 0);
      const outTokens = Number(raw.out_tokens ?? 0);
      const label = typeof raw.label === "string" && raw.label !== "" ? raw.label : undefined;
      const stopReason = typeof raw.stop_reason === "string" && raw.stop_reason !== "" ? raw.stop_reason : undefined;
      if (idx < 0) {
        next.items = [...next.items, withKey({
          kind: "sub_agent" as const,
          sessionId,
          status,
          label,
          stopReason,
          thinking: "",
          text: "",
          inTokens,
          outTokens,
        }, raw)];
      } else {
        const existing = next.items[idx];
        if (existing.kind !== "sub_agent") break;
        next.items = [
          ...next.items.slice(0, idx),
          { ...existing, status, inTokens, outTokens, label: label ?? existing.label, stopReason: stopReason ?? existing.stopReason },
          ...next.items.slice(idx + 1),
        ];
      }
      break;
    }

    case "sub_agent_output": {
      const sessionId = String(raw.session_id ?? "");
      next.activeSubAgents = state.activeSubAgents.filter(id => id !== sessionId);
      next.workState = next.activeSubAgents.length ? "sub-agent" : "waiting";
      const idx = next.items.findIndex((item) => item.kind === "sub_agent" && item.sessionId === sessionId);
      const label = typeof raw.label === "string" && raw.label !== "" ? raw.label : undefined;
      const stopReason = typeof raw.stop_reason === "string" && raw.stop_reason !== "" ? raw.stop_reason : undefined;
      const prior = idx >= 0 && next.items[idx].kind === "sub_agent" ? next.items[idx] : undefined;
      const item = withKey({
        kind: "sub_agent" as const,
        sessionId,
        status: String(raw.status ?? ""),
        label: label ?? prior?.label,
        stopReason: stopReason ?? prior?.stopReason,
        thinking: String(raw.thinking ?? ""),
        text: String(raw.text ?? ""),
        inTokens: Number(raw.in_tokens ?? 0),
        outTokens: Number(raw.out_tokens ?? 0),
      }, raw);
      next.items = idx < 0
        ? [...next.items, item]
        : [...next.items.slice(0, idx), { ...next.items[idx], ...item }, ...next.items.slice(idx + 1)];
      break;
    }

    default:
      // tool_surface / tool_capability_resolution / prompt_workflow_resolution /
      // session_start 等系统事件不渲染
      break;
  }
  return next;
}
