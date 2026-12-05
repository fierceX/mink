/**
 * Context projections: the committed compactions the live stream announces,
 * read into the record the transcript positions its dividers by.
 *
 * A projection is a view-only event. It never becomes a conversation row, so
 * the item list stays a projection of the committed messages alone and the
 * dividers are re-derived from these records on every rebuild.
 */

import type { ProjectionItem, ProjectionRecord, RawEvent, TranscriptItem } from "./types";

/** Read a committed projection out of a raw event, or null when it is not one. */
export function projectionOf(raw: RawEvent): ProjectionRecord | null {
  if (raw.type !== "context_projection" || String(raw.outcome ?? "") !== "committed") return null;
  const viewGeneration = Number(raw.view_generation);
  const beforeTokens = Number(raw.before_tokens);
  const afterTokens = Number(raw.after_tokens);
  if (!Number.isFinite(viewGeneration) || !Number.isFinite(beforeTokens) || !Number.isFinite(afterTokens)) return null;
  const trigger = String(raw.trigger ?? "");
  const curatorSessionId = typeof raw.curator_session_id === "string" && raw.curator_session_id !== ""
    ? raw.curator_session_id
    : undefined;
  const durationMs = typeof raw.duration_ms === "number" && Number.isFinite(raw.duration_ms) ? raw.duration_ms : undefined;
  const detail = typeof raw.detail === "string" && raw.detail !== "" ? raw.detail : undefined;
  const position = Number(raw.after_conversation_seq ?? 0);
  return {
    id: `${viewGeneration}:${trigger}:${beforeTokens}:${afterTokens}:${curatorSessionId ?? ""}`,
    viewGeneration,
    trigger,
    beforeTokens,
    afterTokens,
    omittedRanges: rangesOf(raw.omitted_ranges),
    ...(curatorSessionId === undefined ? {} : { curatorSessionId }),
    ...(durationMs === undefined ? {} : { durationMs }),
    ...(detail === undefined ? {} : { detail }),
    afterConversationSeq: Number.isFinite(position) ? position : 0,
  };
}

/** The `[start, end]` pairs the event carried, without the malformed ones. */
function rangesOf(value: unknown): [number, number][] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((entry) => {
    if (!Array.isArray(entry) || entry.length !== 2) return [];
    const [start, end] = entry;
    return typeof start === "number" && typeof end === "number" && Number.isFinite(start) && Number.isFinite(end)
      ? [[start, end] as [number, number]]
      : [];
  });
}

/** The divider item one record draws. */
export function projectionItem(record: ProjectionRecord): ProjectionItem {
  return { ...record, kind: "projection", key: `projection:${record.id}` };
}

/**
 * Insert one divider into a live item list: after the committed rows, before
 * the output still streaming in. A rebuild re-derives the same position from
 * the record's conversation seq.
 * @param items - the current item list.
 * @param record - the projection to draw.
 * @returns a new item list with exactly one divider for the record.
 */
export function withProjectionItem(items: readonly TranscriptItem[], record: ProjectionRecord): TranscriptItem[] {
  if (items.some(item => item.kind === "projection" && item.id === record.id)) return [...items];
  let cut = items.length;
  while (cut > 0 && String(items[cut - 1]?.key).startsWith("live:")) cut -= 1;
  return [...items.slice(0, cut), projectionItem(record), ...items.slice(cut)];
}
