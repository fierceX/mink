import type { GoalSnapshot, RawEvent, SessionState, ImageLimits, InputReceipt, TodoResource } from "./types.ts";
import { reduceEvent } from "./reducer.ts";
import { projectionItem, projectionOf, withProjectionItem } from "./projections.ts";
import { conversationToEvents, isProviderWebTool } from "./toolFormat.ts";

function isProviderWebProgress(event: RawEvent): boolean {
  return (event.type === "tool_call" && isProviderWebTool(event.name))
    || (event.type === "tool_result" && isProviderWebTool(event.tool_name));
}

function isTransientProgress(event: RawEvent): boolean {
  return event.type === "text" || event.type === "thinking" || isProviderWebProgress(event);
}
export function projectMessages(state: SessionState, messages: Record<string, unknown>[]): SessionState {
  let output: SessionState = { ...state, items: [], seenTurnEvents: [], messages };
  const overlays = [...state.overlays ?? []];
  // Dividers are re-derived from the records on every rebuild: each one lands
  // after the row it follows, so a merged or reloaded window keeps its place.
  const firstSeq = messages.length > 0 ? Number(messages[0]!.seq) : -Infinity;
  const minRowSeq = Number.isFinite(firstSeq) ? firstSeq : -Infinity;
  const projections = [...state.projections]
    .filter(record => record.afterConversationSeq >= minRowSeq || (record.afterConversationSeq === 0 && minRowSeq <= 1))
    .sort((a, b) => a.afterConversationSeq - b.afterConversationSeq);
  for (const row of messages) {
    while (overlays.length && Number(overlays[0].after_conversation_seq ?? 0) < Number(row.seq)) output = reduceEvent(output, overlays.shift()!);
    while (projections.length && projections[0]!.afterConversationSeq < Number(row.seq)) {
      output = { ...output, items: [...output.items, projectionItem(projections.shift()!)] };
    }
    for (const event of conversationToEvents(row)) output = reduceEvent(output, event);
  }
  for (const event of overlays) output = reduceEvent(output, event);
  for (const record of projections) output = { ...output, items: [...output.items, projectionItem(record)] };
  return { ...output, running: state.running, workState: state.workState, waitElapsedSecs: state.waitElapsedSecs, activeSubAgents: state.activeSubAgents, lastSeq: state.lastSeq, seenTurnEvents: state.seenTurnEvents, lastTurnId: state.lastTurnId };
}
export function mergeTodo(previous: TodoResource, data: TodoResource & { changes?: Record<string, unknown>[] }): TodoResource {
  if ((data.revision ?? 0) <= (previous.revision ?? 0)) return previous;
  let items = (previous.items ?? []).map(item => ({...item}));
  for (const change of data.changes ?? []) {
    const id = change.id ?? (change.item as { id?: string })?.id;
    if (change.change === "removed") { items = items.filter(item => item.id !== id); continue; }
    if (change.change === "added") { items.push(change.item as typeof items[number]); continue; }
    const item = items.find(item => item.id === id); if (!item) continue;
    if (change.change === "updated") item.content = String(change.content);
    else if (change.change === "completed") item.status = "completed";
    else if (change.change === "activated") item.status = "in_progress";
    else if (["paused", "reopened"].includes(String(change.change))) item.status = "pending";
  }
  for (const current of data.items ?? []) { const index = items.findIndex(item => item.id === current.id); if (index < 0) items.push(current); else items[index] = current; }
  return { revision: data.revision, items };
}

/**
 * Fold a REST goal read into the projection.
 *
 * A REST answer carries no stream watermark, so it is applied only while the
 * projection has not advanced since the read started (`readSeq`): a newer
 * stream event is the newer truth and must never be rolled back. Between two
 * answers of the same goal the revision decides; a different goal id or a
 * cleared read is a replacement, so it is accepted while the watermark holds.
 */
export function applyGoalRead(
  state: SessionState,
  goal: GoalSnapshot | null,
  readSeq: number,
): SessionState {
  const snapshot = goal !== null && goal.hidden === true ? null : goal;
  const current = state.goal ?? null;
  if (current !== null && snapshot !== null && current.id === snapshot.id) {
    return snapshot.revision <= current.revision ? state : { ...state, goal: snapshot };
  }
  if (current === null && snapshot === null) return state;
  return state.lastSeq === readSeq ? { ...state, goal: snapshot } : state;
}
function recordOutcome(state: SessionState, event: RawEvent): SessionState {
  const outcome = event.outcome as Record<string,unknown> | undefined;
  const id = event.turn_id ?? outcome?.turn_id;
  return outcome && typeof id === "string" ? {...state,outcomes:{...state.outcomes,[id]:outcome}} : state;
}
export function reduceWorkbench(state: SessionState, event: RawEvent): SessionState {
  if (event.type === "session_snapshot") {
    const caps = (event.capabilities as { image_input?: ImageLimits })?.image_input;
    const conversation = event.conversation as Record<string, unknown>[];
    const nextGen = String(event.generation);
    const maxConversationSeq = conversation.reduce((max, row) => Math.max(max, Number(row.seq ?? 0)), -Infinity);
    const rawProjections = Array.isArray(event.projections)
      ? (event.projections as RawEvent[])
          .map(projectionOf)
          .filter((record): record is NonNullable<typeof record> => record !== null)
      : undefined;
    const baseProjections = rawProjections !== undefined
      ? rawProjections.filter((record, idx, list) =>
          record.afterConversationSeq <= (conversation.length > 0 ? maxConversationSeq : 0)
          && list.findIndex(other => other.id === record.id) === idx,
        )
      : (nextGen === state.generation && conversation.length > 0
          ? state.projections.filter(record => record.afterConversationSeq <= maxConversationSeq)
          : []);
    const projections = baseProjections;
    let next = projectMessages({ ...state, projections, lastSeq: Number(event.stream_sequence), generation: nextGen, currentTurn: event.current_turn as string | null,
      seenTurnEvents: [], lastTurnId: undefined, lastCoreSequence: undefined, overlays: [], resources: event.resources as SessionState["resources"], running: event.running === true, phase: String(event.phase), desynced: false, inputs: event.inputs as InputReceipt[], imageLimits: caps?.kind === "unsupported" ? null : caps,
      // The snapshot is the current truth, goal included: a reopened session must
      // not depend on the next lifecycle change to learn it still has a goal.
      goal: (event.goal as GoalSnapshot | null | undefined)?.hidden ? null : (event.goal as GoalSnapshot | null | undefined) ?? null,
      workState: event.running ? "waiting" : "idle" }, event.conversation as Record<string, unknown>[]);
    next.overlays = (event.progress as RawEvent[] ?? []).filter(progress => !isTransientProgress(progress));
    next = projectMessages(next, next.messages ?? []);
    for (const progress of (event.progress as RawEvent[] ?? [])) if (isTransientProgress(progress)) next = reduceEvent(next, progress);
    if (event.diagnostics) next = reduceEvent(next,event.diagnostics as RawEvent);
    if (event.last_final && !event.running) next = recordOutcome(reduceEvent(next,event.last_final as RawEvent),event.last_final as RawEvent);
    const activity = event.activity as { work_state?: string; wait_elapsed_secs?: number | null; active_sub_agents?: string[] } | undefined;
    if (activity?.work_state) next.workState = activity.work_state;
    next.waitElapsedSecs = activity?.wait_elapsed_secs ?? null;
    next.activeSubAgents = activity?.active_sub_agents ?? [];
    return next;
  }
  if (event.generation !== state.generation || Number(event.stream_sequence) <= state.lastSeq) return state;
  if (event.type === "conversation_committed") {
    const message: Record<string, unknown> = { ...(event.message as Record<string, unknown>), seq: event.conversation_seq };
    const existingRows = state.messages ?? [];
    const duplicate = existingRows.some(row => row.seq === message.seq);
    const rows = duplicate ? [...existingRows] : [...existingRows, message];
    const messageSeq = Number(message.seq);
    const lastExistingSeq = existingRows.length === 0 ? -Infinity : Number(existingRows[existingRows.length - 1]?.seq ?? NaN);
    let next: SessionState;
    if (!duplicate && Number.isFinite(messageSeq) && messageSeq > lastExistingSeq && (state.overlays?.length ?? 0) === 0) {
      let cut = state.items.length;
      while (cut > 0 && String(state.items[cut - 1]?.key).startsWith("live:")) cut -= 1;
      const baseItems = cut === state.items.length ? state.items : state.items.slice(0, cut);
      next = { ...state, items: baseItems, messages: rows };
      for (const ev of conversationToEvents(message)) next = reduceEvent(next, ev);
      next = {
        ...next,
        running: state.running,
        workState: state.workState,
        waitElapsedSecs: state.waitElapsedSecs,
        activeSubAgents: state.activeSubAgents,
        seenTurnEvents: state.seenTurnEvents,
        lastTurnId: state.lastTurnId,
      };
    } else {
      next = projectMessages(state, rows);
    }
    next.lastSeq = Number(event.stream_sequence);
    if (next.resources && Array.isArray(message.content)) {
      next.resources = { ...next.resources, plan: {...next.resources.plan}, todo: {...next.resources.todo} };
      for (const block of message.content) {
        if (block._mink?.artifacts) {
          const existing = [...next.resources.artifacts ?? []];
          for (const artifact of block._mink.artifacts) if (!existing.some(row => row.id === artifact.id)) existing.push(artifact);
          next.resources.artifacts = existing;
        }
        const presentation = block._mink?.presentation;
        if (presentation?.kind === "todo") next.resources.todo = mergeTodo(next.resources.todo, presentation.data);
        if (presentation?.kind === "plan") {
          const data = presentation.data;
          if (data.transition === "confirmed") next.resources.plan = {plan:data.content,draft:null};
          if (data.transition === "cleared") next.resources.plan = {plan:null,draft:null};
          if (data.transition === "draft_saved") next.resources.plan.draft = data.content;
          if (data.transition === "draft_cancelled") next.resources.plan.draft = null;
        }
      }
    }
    if (message.role === "user" && typeof message.content === "string") {
      const inputId = (message._mink as { input_id?: string })?.input_id;
      next.inputs = state.inputs?.map(input => input.input_id === inputId ? { ...input, status: "applied" } : input);
    }
    return next;
  }
  if (event.type === "inputs_updated") {
    const applied = new Set((state.messages ?? []).map(row => (row._mink as { input_id?: string })?.input_id));
    return { ...state, inputs: (event.inputs as InputReceipt[]).map(receipt => applied.has(receipt.input_id) ? {...receipt,status:"applied"} : receipt), lastSeq: Number(event.stream_sequence) };
  }
  if (event.type === "phase_updated") return {...state,phase:String(event.phase),desynced:event.phase === "closed" || state.desynced,lastSeq:Number(event.stream_sequence)};
  if (event.type === "context_projection") {
    // A committed compaction never becomes a row: record it and draw the
    // divider now, so the reader sees it before the next rebuild re-derives it.
    const record = projectionOf(event);
    const watermark = Math.max(state.lastSeq, Number(event.stream_sequence));
    if (record === null || state.projections.some(entry => entry.id === record.id)) return { ...state, lastSeq: watermark };
    return {
      ...state,
      projections: [...state.projections, record],
      items: withProjectionItem(state.items, record),
      lastSeq: watermark,
    };
  }
  if (event.type === "goal_updated") {
    // A cleared goal arrives as null; a goal the user cleared carries
    // `hidden` and must not be presented as an active one either.
    const snapshot = (event.goal ?? null) as GoalSnapshot | null;
    return { ...state, goal: snapshot?.hidden ? null : snapshot, lastSeq: Number(event.stream_sequence) };
  }
  if (isProviderWebProgress(event)) return reduceEvent(state, event);
  // Locally executed tools are already in the formal history.
  if (event.type === "tool_call" || event.type === "tool_result") return { ...state, workState: event.type === "tool_call" ? "tool" : "waiting", waitElapsedSecs: null, lastSeq: Number(event.stream_sequence) };
  const next = event.type === "turn_final" ? recordOutcome(reduceEvent(state,event),event) : reduceEvent(state,event);
  if (event.type === "retry" || event.type === "turn_final") {
    next.items = next.items.filter(item => item.kind !== "tool" || !isProviderWebTool(item.name) || !String(item.key).startsWith("live:"));
  }
  if (["error","signal","sub_agent_status","sub_agent_output","retry","compact","stop","turn_error","turn_final"].includes(event.type)) next.overlays = [...state.overlays ?? [], event];
  if (event.type === "turn_started") { next.currentTurn = String(event.turn_id); next.phase = "running"; }
  if (event.type === "turn_final") { next.currentTurn = null; if (!["closing","closed"].includes(state.phase ?? "")) next.phase = "idle"; }
  return next;
}
