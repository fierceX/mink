use crate::model::TraceGraph;
use crate::schema::{HTML_CSP, MINK_SESSION_TITLE};
use anyhow::Result;

/// Render a [`TraceGraph`] into a self-contained single-file interactive HTML
/// trace report (zero external dependencies / CDNs, light & dark theme aware).
pub fn to_html(graph: &TraceGraph) -> Result<String> {
    let raw_json = serde_json::to_string(graph)?;
    let safe_json = escape_json_for_html_script(&raw_json);

    let title_text = graph
        .spans
        .first()
        .and_then(|s| s.attributes.get(MINK_SESSION_TITLE))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&graph.root_session_id);
    let safe_title = escape_html(title_text);

    Ok(format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="{HTML_CSP}">
<title>Mink Trace · {safe_title}</title>
<style>
{HTML_CSS}
</style>
</head>
<body>
<div class="app">
  <header class="topbar" id="summary-header"></header>
  <details class="hotspots" id="hotspots-section">
    <summary class="section-summary">耗时瓶颈聚合（Hotspots）</summary>
    <div class="hotspots-grid" id="hotspots-grid"></div>
  </details>
  <section class="toolbar" id="toolbar">
    <div class="toolbar-group">
      <button type="button" class="toggle-btn" id="btn-errors" aria-pressed="false">只看错误</button>
      <button type="button" class="toggle-btn" id="btn-subagents" aria-pressed="false">只看含子代理</button>
      <select id="sort-select" class="select-input" aria-label="排序方式">
        <option value="chrono">按时间顺序</option>
        <option value="dur_desc">按耗时降序</option>
        <option value="cache_asc">按缓存命中率升序</option>
        <option value="output_desc">按输出 Token 降序</option>
      </select>
    </div>
    <div class="toolbar-search">
      <input id="search-input" type="search" placeholder="搜索需求预览、工具名、模型名、修改文件、Turn ID..." autocomplete="off">
      <span class="match-count" id="match-count"></span>
    </div>
  </section>
  <main class="workspace">
    <div class="waterfall-pane" id="waterfall-pane"></div>
    <aside class="inspector-pane" id="inspector-pane">
      <div class="inspector-empty">点击左侧任意 Turn 或 Span 查看完整属性与明细</div>
    </aside>
  </main>
</div>
<script id="mink-trace-data" type="application/json">{safe_json}</script>
<script>
{HTML_JS}
</script>
</body>
</html>
"#
    ))
}

fn escape_json_for_html_script(raw_json: &str) -> String {
    raw_json
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

const HTML_CSS: &str = r#"
:root {
  color-scheme: light dark;
  --bg: #f6f8fa;
  --surface: #ffffff;
  --surface-alt: #f0f3f7;
  --border: #d8dee6;
  --text: #1b2430;
  --muted: #5e6a7c;
  --accent: #2563eb;
  --llm: #2563eb;
  --tool: #16a34a;
  --ptc: #0891b2;
  --subagent: #9333ea;
  --compact: #ea580c;
  --turn: #475569;
  --error: #dc2626;
  --cancelled: #64748b;
  --error-bg: rgba(220, 38, 38, 0.12);
  --warn-bg: rgba(234, 88, 12, 0.12);
  --shadow: 0 1px 3px rgba(15, 23, 42, 0.08);
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0d1117;
    --surface: #161b22;
    --surface-alt: #1f2630;
    --border: #30363d;
    --text: #e6edf3;
    --muted: #8b949e;
    --accent: #60a5fa;
    --llm: #3b82f6;
    --tool: #22c55e;
    --ptc: #06b6d4;
    --subagent: #a855f7;
    --compact: #f97316;
    --turn: #94a3b8;
    --error: #f87171;
    --cancelled: #94a3b8;
    --error-bg: rgba(248, 113, 113, 0.16);
    --warn-bg: rgba(249, 115, 22, 0.16);
    --shadow: 0 1px 4px rgba(0, 0, 0, 0.35);
  }
}
* { box-sizing: border-box; }
body {
  margin: 0;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
  background: var(--bg);
  color: var(--text);
  font-size: 13px;
  line-height: 1.45;
}
.app {
  max-width: 1640px;
  margin: 0 auto;
  padding: 14px 18px 24px;
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.topbar, .hotspots, .toolbar, .waterfall-pane, .inspector-pane {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 8px;
  box-shadow: var(--shadow);
}
.topbar { padding: 14px 16px; }
.header-title-row {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  justify-content: space-between;
  gap: 10px;
  margin-bottom: 10px;
}
.header-title {
  font-size: 17px;
  font-weight: 600;
  margin: 0;
}
.header-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
  font-size: 12px;
  color: var(--muted);
}
.mono {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
}
.badge {
  display: inline-flex;
  align-items: center;
  padding: 1px 7px;
  border-radius: 999px;
  font-size: 11px;
  font-weight: 600;
  background: var(--surface-alt);
  border: 1px solid var(--border);
}
.badge-warn { background: var(--warn-bg); color: var(--compact); border-color: transparent; }
.badge-err { background: var(--error-bg); color: var(--error); border-color: transparent; }
.badge-ok { background: rgba(22, 163, 74, 0.14); color: var(--tool); border-color: transparent; }
.badge-cancel { background: rgba(100, 116, 139, 0.18); color: var(--cancelled); border-color: transparent; }
.badge-sub { background: rgba(147, 51, 234, 0.14); color: var(--subagent); border-color: transparent; }
.kpi-grid {
  display: grid;
  /* Keep columns wide enough for "Cache Read 26.3M · Cache Create 0" (≈241px
     card) so the token split never bleeds past the card border. */
  grid-template-columns: repeat(auto-fit, minmax(min(100%, 250px), 1fr));
  gap: 10px;
}
.kpi-card {
  background: var(--surface-alt);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 8px 10px;
  min-width: 0;
}
.kpi-label { font-size: 11px; color: var(--muted); }
.kpi-value { font-size: 17px; font-weight: 700; margin-top: 2px; overflow-wrap: anywhere; }
.kpi-sub { font-size: 11px; color: var(--muted); margin-top: 2px; overflow-wrap: anywhere; }
.kpi-danger .kpi-value { color: var(--error); }
.kpi-hit .kpi-value { color: var(--tool); }
.kpi-io .kpi-value { font-size: 15px; }
.tok-inline { white-space: nowrap; }
.tok-num { font-variant-numeric: tabular-nums; white-space: nowrap; }
/* Inside KPI cards the metric pair wraps instead of overflowing the card. */
.kpi-card .tok-inline { white-space: normal; }
.text-danger { color: var(--error); font-weight: 600; }

.hotspots { padding: 8px 14px; }
.section-summary {
  cursor: pointer;
  font-weight: 600;
  font-size: 13px;
  user-select: none;
  padding: 4px 0;
}
.hotspots-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(420px, 1fr));
  gap: 14px;
  padding: 10px 0 4px;
}
.hotspot-box h3 { margin: 0 0 6px; font-size: 12px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.03em; }
.hotspot-table { width: 100%; border-collapse: collapse; font-size: 12px; }
.hotspot-table th, .hotspot-table td {
  text-align: left;
  padding: 4px 6px;
  border-bottom: 1px solid var(--border);
  white-space: nowrap;
}
.hotspot-table td.num, .hotspot-table th.num { text-align: right; }
.hbar-wrap {
  width: 90px;
  height: 7px;
  background: var(--surface-alt);
  border-radius: 4px;
  overflow: hidden;
  display: inline-block;
  vertical-align: middle;
}
.hbar-fill { height: 100%; border-radius: 4px; }

.toolbar {
  padding: 10px 14px;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}
.toolbar-group { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
.toolbar-search { display: flex; align-items: center; gap: 8px; flex: 1; max-width: 520px; min-width: 240px; }
.toolbar-search input {
  width: 100%;
  padding: 6px 10px;
  border-radius: 6px;
  border: 1px solid var(--border);
  background: var(--bg);
  color: var(--text);
  font-size: 12px;
}
.match-count { font-size: 12px; color: var(--muted); white-space: nowrap; }
.toggle-btn, .select-input {
  padding: 5px 10px;
  border-radius: 6px;
  border: 1px solid var(--border);
  background: var(--surface-alt);
  color: var(--text);
  font-size: 12px;
  cursor: pointer;
}
.toggle-btn[aria-pressed="true"] {
  background: var(--accent);
  color: #fff;
  border-color: var(--accent);
}

.workspace {
  display: grid;
  grid-template-columns: minmax(0, 1fr) 390px;
  gap: 12px;
  align-items: start;
}
@media (max-width: 1080px) {
  .workspace { grid-template-columns: 1fr; }
}
.waterfall-pane {
  overflow: hidden;
}
.turn-card {
  border-bottom: 1px solid var(--border);
}
.turn-card:last-child { border-bottom: none; }
.turn-row {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  padding: 8px 12px;
  cursor: pointer;
  user-select: none;
}
.turn-row:hover { background: var(--surface-alt); }
.turn-row.selected { outline: 2px solid var(--accent); outline-offset: -2px; background: var(--surface-alt); }
.chev {
  width: 14px;
  text-align: center;
  color: var(--muted);
  font-size: 11px;
  flex-shrink: 0;
}
.turn-id { font-weight: 600; flex-shrink: 0; }
.turn-time { font-size: 11px; color: var(--muted); flex-shrink: 0; }
.turn-dur { font-weight: 600; font-size: 12px; flex-shrink: 0; min-width: 62px; text-align: right; }
.turn-counts { font-size: 11px; color: var(--muted); flex-shrink: 0; }
.turn-row .tok-inline { font-size: 11px; color: var(--muted); flex-shrink: 0; }
.turn-preview {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--muted);
}
/* Narrow viewports: drop the time range and give the preview its own line so
   the fixed-width metrics never spill outside the pane. */
@media (max-width: 720px) {
  .turn-time { display: none; }
  .turn-preview { flex-basis: 100%; }
}

.turn-children {
  display: none;
  border-top: 1px dashed var(--border);
  background: var(--bg);
}
.turn-card.expanded > .turn-children { display: block; }
.span-row {
  display: grid;
  grid-template-columns: minmax(240px, 46%) minmax(180px, 1fr) 72px;
  align-items: center;
  gap: 10px;
  padding: 4px 12px;
  border-bottom: 1px solid rgba(128, 128, 128, 0.12);
  cursor: pointer;
  font-size: 12px;
}
.span-row:hover { background: var(--surface-alt); }
.span-row.selected { background: var(--surface-alt); outline: 1px solid var(--accent); outline-offset: -1px; }
.span-label {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.kind-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  flex-shrink: 0;
}
.span-name { overflow: hidden; text-overflow: ellipsis; }
.span-submeta { font-size: 11px; color: var(--muted); flex-shrink: 0; }
.span-submeta.submeta-warn { color: var(--compact); font-weight: 600; }
.gantt-track {
  position: relative;
  height: 14px;
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 3px;
  overflow: hidden;
}
.gantt-bar {
  position: absolute;
  top: 1px;
  bottom: 1px;
  min-width: 2px;
  border-radius: 2px;
}
.span-dur { text-align: right; font-size: 11px; color: var(--muted); }

.inspector-pane {
  padding: 12px 14px;
  position: sticky;
  top: 12px;
  max-height: calc(100vh - 24px);
  overflow-y: auto;
}
.inspector-empty { color: var(--muted); padding: 24px 8px; text-align: center; }
.inspector-head { margin-bottom: 10px; border-bottom: 1px solid var(--border); padding-bottom: 8px; }
.inspector-title { font-size: 14px; font-weight: 700; word-break: break-word; margin: 0 0 6px; }
.inspector-badges { display: flex; flex-wrap: wrap; gap: 6px; }
.kv-table { width: 100%; border-collapse: collapse; font-size: 12px; margin-bottom: 10px; }
.kv-table td {
  padding: 4px 4px;
  border-bottom: 1px solid rgba(128, 128, 128, 0.14);
  vertical-align: top;
}
.kv-key { color: var(--muted); width: 42%; word-break: break-word; }
.kv-val { word-break: break-all; }
.io-block { margin-top: 8px; }
.io-label { font-size: 11px; font-weight: 600; color: var(--muted); margin-bottom: 4px; }
pre.io-code {
  margin: 0;
  padding: 8px;
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 6px;
  overflow-x: auto;
  white-space: pre-wrap;
  word-break: break-word;
  font-size: 11px;
  max-height: 240px;
}
.empty-list { padding: 24px; text-align: center; color: var(--muted); }
"#;

const HTML_JS: &str = r#"
(function () {
  "use strict";
  const raw = document.getElementById("mink-trace-data").textContent;
  const graph = JSON.parse(raw);

  const KIND_COLORS = {
    session: "var(--turn)",
    turn: "var(--turn)",
    llm_request: "var(--llm)",
    tool_call: "var(--tool)",
    ptc_call: "var(--ptc)",
    sub_agent: "var(--subagent)",
    compaction: "var(--compact)"
  };

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function fmtDur(ms) {
    if (ms < 1000) return ms + "ms";
    if (ms < 60000) return (ms / 1000).toFixed(2) + "s";
    const m = Math.floor(ms / 60000);
    const s = ((ms % 60000) / 1000).toFixed(1);
    if (m < 60) return m + "m " + s + "s";
    const h = Math.floor(m / 60);
    return h + "h " + (m % 60) + "m";
  }

  function fmtInt(n) {
    return Number(n || 0).toLocaleString();
  }

  // Compact token counts (1.03B / 6.88M / 12.4K) keep 3 significant digits so
  // KPI and Turn rows stay scannable; hover titles carry the exact integer.
  function fmtCompact(n) {
    let v = Number(n || 0);
    const units = ["", "K", "M", "B"];
    let i = 0;
    while (i < units.length - 1 && Math.abs(v) >= 999.5) {
      v = v / 1000;
      i++;
    }
    if (i === 0) return fmtInt(v);
    const intDigits = String(Math.trunc(Math.abs(v))).length;
    let s = v.toFixed(Math.max(0, 3 - intDigits));
    if (s.indexOf(".") >= 0) s = s.replace(/\.?0+$/, "");
    return s + units[i];
  }

  function tokNum(n) {
    const span = el("span", "tok-num", fmtCompact(n));
    span.title = fmtInt(n) + " tokens";
    return span;
  }

  // Build "In:12.4K Out:3.1K"-style inline metrics; each number keeps its
  // exact count in a hover title. parts: [label, value, separatorAfter?].
  function tokInline(parts) {
    const span = el("span", "tok-inline mono");
    parts.forEach((p, i) => {
      if (i > 0) {
        const prev = parts[i - 1];
        span.appendChild(document.createTextNode(prev.length > 2 ? prev[2] : " "));
      }
      if (p[0]) span.appendChild(document.createTextNode(p[0]));
      span.appendChild(tokNum(p[1]));
    });
    return span;
  }

  // cache_read / (input + cache_read + cache_creation); null when nothing billed.
  function hitRatio(input, cacheRead, cacheCreate) {
    const denom = Number(input || 0) + Number(cacheRead || 0) + Number(cacheCreate || 0);
    return denom > 0 ? Number(cacheRead || 0) / denom : null;
  }

  function pctText(ratio) {
    return (ratio * 100).toFixed(1) + "%";
  }

  // Below this ratio a turn / request is treated as cache invalidation.
  const CACHE_WARN_RATIO = 0.8;

  function fmtTime(ms) {
    if (!ms) return "-";
    const d = new Date(ms);
    const pad = (x) => String(x).padStart(2, "0");
    return (
      d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate()) + " " +
      pad(d.getHours()) + ":" + pad(d.getMinutes()) + ":" + pad(d.getSeconds())
    );
  }

  function fmtShortTime(ms) {
    if (!ms) return "-";
    const d = new Date(ms);
    const pad = (x) => String(x).padStart(2, "0");
    return pad(d.getHours()) + ":" + pad(d.getMinutes()) + ":" + pad(d.getSeconds());
  }

  function statusBadge(status) {
    if (status === "error") return el("span", "badge badge-err", "ERROR");
    if (status === "cancelled") return el("span", "badge badge-cancel", "CANCELLED");
    return el("span", "badge badge-ok", "OK");
  }

  function spanColor(span) {
    if (span.status === "error") return "var(--error)";
    if (span.status === "cancelled") return "var(--cancelled)";
    return KIND_COLORS[span.kind] || "var(--accent)";
  }

  const spanById = new Map();
  const childrenByParent = new Map();
  for (const sp of graph.spans) {
    spanById.set(sp.span_id, sp);
    if (sp.parent_span_id) {
      let arr = childrenByParent.get(sp.parent_span_id);
      if (!arr) {
        arr = [];
        childrenByParent.set(sp.parent_span_id, arr);
      }
      arr.push(sp);
    }
  }

  function collectSubtree(rootId) {
    const out = [];
    const visited = new Set();
    const stack = [{ span: spanById.get(rootId), relDepth: 0 }];
    while (stack.length > 0) {
      const cur = stack.pop();
      if (!cur.span || visited.has(cur.span.span_id)) continue;
      visited.add(cur.span.span_id);
      out.push(cur);
      const kids = (childrenByParent.get(cur.span.span_id) || []).slice().sort((a, b) => {
        if (a.start_ms !== b.start_ms) return b.start_ms - a.start_ms;
        return (a.end_ms - a.start_ms) - (b.end_ms - b.start_ms);
      });
      for (const k of kids) {
        stack.push({ span: k, relDepth: cur.relDepth + 1 });
      }
    }
    return out;
  }

  const rootTurns = [];
  const otherRoots = [];
  for (const sp of graph.spans) {
    if (sp.parent_span_id === graph.root_span_id) {
      if (sp.kind === "turn") {
        rootTurns.push(sp);
      } else {
        otherRoots.push(sp);
      }
    }
  }

  const turnEntries = rootTurns.map((turn, idx) => {
    const sub = collectSubtree(turn.span_id);
    let llmCount = 0;
    let toolCount = 0;
    let subagentCount = 0;
    let hasError = turn.status === "error";
    const tok = { input: 0, cacheRead: 0, cacheCreate: 0, output: 0 };
    const searchParts = [
      turn.name || "",
      turn.billing_turn_id || "",
      (turn.attributes && turn.attributes["mink.turn.user_preview"]) || ""
    ];
    if (turn.attributes && Array.isArray(turn.attributes["mink.turn.touched_files"])) {
      for (const f of turn.attributes["mink.turn.touched_files"]) searchParts.push(String(f));
    }
    for (let i = 1; i < sub.length; i++) {
      const s = sub[i].span;
      if (s.kind === "llm_request") {
        llmCount++;
        if (s.attributes) {
          tok.input += Number(s.attributes["gen_ai.usage.input_tokens"] || 0);
          tok.cacheRead += Number(s.attributes["gen_ai.usage.cache_read.input_tokens"] || 0);
          tok.cacheCreate += Number(s.attributes["gen_ai.usage.cache_creation.input_tokens"] || 0);
          tok.output += Number(s.attributes["gen_ai.usage.output_tokens"] || 0);
        }
      }
      else if (s.kind === "tool_call" || s.kind === "ptc_call") toolCount++;
      else if (s.kind === "sub_agent") subagentCount++;
      if (s.status === "error") hasError = true;
      searchParts.push(s.name || "");
      if (s.attributes) {
        if (s.attributes["gen_ai.tool.name"]) searchParts.push(String(s.attributes["gen_ai.tool.name"]));
        if (s.attributes["gen_ai.request.model"]) searchParts.push(String(s.attributes["gen_ai.request.model"]));
      }
    }
    return {
      index: idx + 1,
      turn,
      durationMs: Math.max(0, turn.end_ms - turn.start_ms),
      llmCount,
      toolCount,
      subagentCount,
      hasError,
      tokens: tok,
      // null when the turn issued no billed LLM request.
      turnCacheRatio: llmCount > 0 ? hitRatio(tok.input, tok.cacheRead, tok.cacheCreate) : null,
      searchText: searchParts.join("\n").toLowerCase(),
      subtree: sub
    };
  });

  const activeDurationMs = turnEntries.reduce((acc, t) => acc + t.durationMs, 0);

  // 1. Summary Header
  (function renderHeader() {
    const header = document.getElementById("summary-header");
    const rootSpan = spanById.get(graph.root_span_id);
    const title = (rootSpan && rootSpan.attributes && rootSpan.attributes["mink.session.title"]) || graph.root_session_id;
    const sum = graph.summary;

    const topRow = el("div", "header-title-row");
    topRow.appendChild(el("h1", "header-title", title));
    const meta = el("div", "header-meta");
    meta.appendChild(el("span", "mono", "session: " + graph.root_session_id));
    meta.appendChild(el("span", "mono", "trace: " + graph.trace_id));
    if (sum.estimated_span_count > 0) {
      meta.appendChild(el("span", "badge badge-warn", "含老会话估算耗时 (" + sum.estimated_span_count + " spans)"));
    }
    topRow.appendChild(meta);
    header.appendChild(topRow);

    const kpis = el("div", "kpi-grid");
    function addKpi(label, value, sub, danger, extraClass) {
      const card = el("div", "kpi-card" + (danger ? " kpi-danger" : "") + (extraClass ? " " + extraClass : ""));
      card.appendChild(el("div", "kpi-label", label));
      const valueBox = el("div", "kpi-value");
      if (value instanceof Node) valueBox.appendChild(value);
      else valueBox.textContent = String(value);
      card.appendChild(valueBox);
      if (sub) {
        const subBox = el("div", "kpi-sub");
        if (sub instanceof Node) subBox.appendChild(sub);
        else subBox.textContent = String(sub);
        card.appendChild(subBox);
      }
      kpis.appendChild(card);
    }

    const tok = sum.tokens || {};
    const tokIn = Number(tok.input_tokens || 0);
    const tokOut = Number(tok.output_tokens || 0);
    const cacheRead = Number(tok.cache_read_tokens || 0);
    const cacheCreate = Number(tok.cache_creation_tokens || 0);
    const totalInput = tokIn + cacheRead + cacheCreate;
    const cachePct = sum.cache_hit_ratio !== undefined && sum.cache_hit_ratio !== null
      ? (sum.cache_hit_ratio * 100).toFixed(2) + "%"
      : "N/A";

    // Cache card: hit ratio up front, read/create split underneath.
    const cacheSub = tokInline([["Cache Read ", cacheRead, " · "], ["Cache Create ", cacheCreate]]);
    // In is *uncached* new input only; cache reads stay in the cache card so the
    // two numbers never blur into one inflated input figure.
    const ioValue = tokInline([["In ", tokIn, " · "], ["Out ", tokOut]]);
    const ioSub = el("span");
    ioSub.appendChild(document.createTextNode("含缓存总输入 "));
    ioSub.appendChild(tokNum(totalInput));
    ioSub.appendChild(document.createTextNode(
      "（hover 看精确值）" +
      (sum.unattributed_tokens
        ? " | 孤儿: " + fmtInt(
            (sum.unattributed_tokens.input_tokens || 0)
            + (sum.unattributed_tokens.output_tokens || 0)
            + (sum.unattributed_tokens.cache_read_tokens || 0)
            + (sum.unattributed_tokens.cache_creation_tokens || 0)
          )
        : "")
    ));

    addKpi("活跃耗时 / 墙钟跨度", fmtDur(activeDurationMs), "墙钟总跨度 " + fmtDur(sum.total_duration_ms), false);
    addKpi("总轮次 (Turns)", fmtInt(sum.turn_count), "会话容器 " + fmtInt(sum.session_count), false);
    addKpi("LLM 请求", fmtInt(sum.llm_request_count), "Compaction " + fmtInt(sum.compaction_count), false);
    addKpi("工具调用 (含 PTC)", fmtInt((sum.tool_call_count || 0) + (sum.ptc_call_count || 0)), "PTC 子调用 " + fmtInt(sum.ptc_call_count), false);
    addKpi("子代理 (SubAgents)", fmtInt(sum.subagent_count), "递归子会话数", false);
    addKpi("错误数 (Errors)", fmtInt(sum.error_count), "状态为 error 的 Span", (sum.error_count || 0) > 0);
    addKpi("缓存命中率 (Cache)", cachePct, cacheSub, false, "kpi-hit");
    addKpi("输入 / 输出 Token", ioValue, ioSub, false, "kpi-io");
    header.appendChild(kpis);
  })();

  // 2. Hotspots Aggregation
  (function renderHotspots() {
    const grid = document.getElementById("hotspots-grid");
    const toolsMap = new Map();
    const modelsMap = new Map();

    for (const sp of graph.spans) {
      const dur = Math.max(0, sp.end_ms - sp.start_ms);
      if (sp.kind === "tool_call" || sp.kind === "ptc_call") {
        const name = (sp.attributes && sp.attributes["gen_ai.tool.name"]) || sp.name || "unknown";
        let rec = toolsMap.get(name);
        if (!rec) {
          rec = { name, calls: 0, totalMs: 0, errors: 0 };
          toolsMap.set(name, rec);
        }
        rec.calls++;
        rec.totalMs += dur;
        if (sp.status === "error") rec.errors++;
      } else if (sp.kind === "llm_request") {
        const model = (sp.attributes && sp.attributes["gen_ai.request.model"]) || sp.name || "unknown";
        let rec = modelsMap.get(model);
        if (!rec) {
          rec = { model, reqs: 0, totalMs: 0, input: 0, cacheRead: 0, cacheCreate: 0, output: 0 };
          modelsMap.set(model, rec);
        }
        rec.reqs++;
        rec.totalMs += dur;
        if (sp.attributes) {
          rec.input += Number(sp.attributes["gen_ai.usage.input_tokens"] || 0);
          rec.cacheRead += Number(sp.attributes["gen_ai.usage.cache_read.input_tokens"] || 0);
          rec.cacheCreate += Number(sp.attributes["gen_ai.usage.cache_creation.input_tokens"] || 0);
          rec.output += Number(sp.attributes["gen_ai.usage.output_tokens"] || 0);
        }
      }
    }

    const toolRows = Array.from(toolsMap.values()).sort((a, b) => b.totalMs - a.totalMs);
    const maxToolMs = Math.max(1, ...toolRows.map((r) => r.totalMs));
    const toolBox = el("div", "hotspot-box");
    toolBox.appendChild(el("h3", "", "工具耗时排行 (" + toolRows.length + ")"));
    const tTable = el("table", "hotspot-table");
    const tHead = el("thead");
    const thr = el("tr");
    for (const [h, num] of [["工具", false], ["次数", true], ["总耗时", true], ["平均", true], ["错误", true], ["占比", false]]) {
      thr.appendChild(el("th", num ? "num" : "", h));
    }
    tHead.appendChild(thr);
    tTable.appendChild(tHead);
    const tBody = el("tbody");
    for (const r of toolRows) {
      const tr = el("tr");
      tr.appendChild(el("td", "mono", r.name));
      tr.appendChild(el("td", "num", fmtInt(r.calls)));
      tr.appendChild(el("td", "num", fmtDur(r.totalMs)));
      tr.appendChild(el("td", "num", fmtDur(Math.round(r.totalMs / r.calls))));
      tr.appendChild(el("td", "num" + (r.errors > 0 ? " text-danger" : ""), fmtInt(r.errors)));
      const barTd = el("td");
      const wrap = el("span", "hbar-wrap");
      const fill = el("span", "hbar-fill");
      fill.style.width = Math.max(2, (r.totalMs / maxToolMs) * 100) + "%";
      fill.style.background = "var(--tool)";
      wrap.appendChild(fill);
      barTd.appendChild(wrap);
      tr.appendChild(barTd);
      tBody.appendChild(tr);
    }
    tTable.appendChild(tBody);
    toolBox.appendChild(tTable);
    grid.appendChild(toolBox);

    const modelRows = Array.from(modelsMap.values()).sort((a, b) => b.totalMs - a.totalMs);
    const maxModelMs = Math.max(1, ...modelRows.map((r) => r.totalMs));
    const modelBox = el("div", "hotspot-box");
    modelBox.appendChild(el("h3", "", "模型用量排行 (" + modelRows.length + ")"));
    const mTable = el("table", "hotspot-table");
    const mHead = el("thead");
    const mhr = el("tr");
    for (const [h, num] of [["模型", false], ["请求", true], ["耗时", true], ["Input", true], ["CacheRead", true], ["Output", true], ["命中率", true], ["占比", false]]) {
      mhr.appendChild(el("th", num ? "num" : "", h));
    }
    mHead.appendChild(mhr);
    mTable.appendChild(mHead);
    const mBody = el("tbody");
    for (const r of modelRows) {
      const tr = el("tr");
      const denom = r.input + r.cacheRead + r.cacheCreate;
      const ratio = denom > 0 ? ((r.cacheRead / denom) * 100).toFixed(1) + "%" : "-";
      tr.appendChild(el("td", "mono", r.model));
      tr.appendChild(el("td", "num", fmtInt(r.reqs)));
      tr.appendChild(el("td", "num", fmtDur(r.totalMs)));
      tr.appendChild(el("td", "num", fmtInt(r.input)));
      tr.appendChild(el("td", "num", fmtInt(r.cacheRead)));
      tr.appendChild(el("td", "num", fmtInt(r.output)));
      tr.appendChild(el("td", "num", ratio));
      const barTd = el("td");
      const wrap = el("span", "hbar-wrap");
      const fill = el("span", "hbar-fill");
      fill.style.width = Math.max(2, (r.totalMs / maxModelMs) * 100) + "%";
      fill.style.background = "var(--llm)";
      wrap.appendChild(fill);
      barTd.appendChild(wrap);
      tr.appendChild(barTd);
      mBody.appendChild(tr);
    }
    mTable.appendChild(mBody);
    modelBox.appendChild(mTable);
    grid.appendChild(modelBox);
  })();

  // 3. Inspector Drawer
  let selectedRowEl = null;
  function selectSpan(span, rowEl) {
    if (selectedRowEl) selectedRowEl.classList.remove("selected");
    selectedRowEl = rowEl;
    if (selectedRowEl) selectedRowEl.classList.add("selected");

    const pane = document.getElementById("inspector-pane");
    pane.textContent = "";

    const head = el("div", "inspector-head");
    head.appendChild(el("h2", "inspector-title", span.name));
    const badges = el("div", "inspector-badges");
    badges.appendChild(el("span", "badge", span.kind));
    badges.appendChild(statusBadge(span.status));
    badges.appendChild(el("span", "badge", span.timing_source));
    head.appendChild(badges);
    pane.appendChild(head);

    const table = el("table", "kv-table");
    const tbody = el("tbody");
    function addRow(k, v, mono) {
      if (v === undefined || v === null || v === "") return;
      const tr = el("tr");
      tr.appendChild(el("td", "kv-key mono", k));
      tr.appendChild(el("td", "kv-val" + (mono ? " mono" : ""), v));
      tbody.appendChild(tr);
    }

    addRow("duration", fmtDur(Math.max(0, span.end_ms - span.start_ms)), true);
    addRow("start_time", fmtTime(span.start_ms), true);
    addRow("end_time", fmtTime(span.end_ms), true);
    addRow("span_id", span.span_id, true);
    addRow("parent_span_id", span.parent_span_id, true);
    addRow("session_id", span.session_id, true);
    addRow("billing_turn_id", span.billing_turn_id, true);
    addRow("depth", String(span.depth), true);

    const attrs = span.attributes || {};
    const ioInput = attrs["mink.tool.input"];
    const ioOutput = attrs["mink.tool.output"];
    for (const key of Object.keys(attrs)) {
      if (key === "mink.tool.input" || key === "mink.tool.output") continue;
      const val = attrs[key];
      const text = typeof val === "object" ? JSON.stringify(val) : String(val);
      addRow(key, text, true);
    }
    table.appendChild(tbody);
    pane.appendChild(table);

    if (ioInput !== undefined) {
      const box = el("div", "io-block");
      box.appendChild(el("div", "io-label", "mink.tool.input"));
      const pre = el("pre", "io-code");
      pre.appendChild(el("code", "", String(ioInput)));
      box.appendChild(pre);
      pane.appendChild(box);
    }
    if (ioOutput !== undefined) {
      const box = el("div", "io-block");
      box.appendChild(el("div", "io-label", "mink.tool.output"));
      const pre = el("pre", "io-code");
      pre.appendChild(el("code", "", String(ioOutput)));
      box.appendChild(pre);
      pane.appendChild(box);
    }
  }

  // 4. Waterfall Rendering (lazy per Turn)
  let onlyErrors = false;
  let onlySubagents = false;
  let sortMode = "chrono";
  let searchQuery = "";

  function buildSpanRow(item, winStart, winDur) {
    const sp = item.span;
    const row = el("div", "span-row");
    const label = el("div", "span-label");
    label.style.paddingLeft = (item.relDepth * 16) + "px";

    const dot = el("span", "kind-dot");
    dot.style.background = spanColor(sp);
    label.appendChild(dot);

    const nameSpan = el("span", "span-name", sp.name);
    label.appendChild(nameSpan);

    if (sp.kind === "llm_request" && sp.attributes && sp.attributes["gen_ai.usage.output_tokens"] !== undefined) {
      const inTok = Number(sp.attributes["gen_ai.usage.input_tokens"] || 0);
      const cacheRead = Number(sp.attributes["gen_ai.usage.cache_read.input_tokens"] || 0);
      const cacheCreate = Number(sp.attributes["gen_ai.usage.cache_creation.input_tokens"] || 0);
      const outTok = Number(sp.attributes["gen_ai.usage.output_tokens"] || 0);
      // New (uncached) input vs output, plus this single request's cache hit
      // ratio so a prefix-cache break can be pinned to one request.
      const ratio = hitRatio(inTok, cacheRead, cacheCreate);
      const meta = el("span", "span-submeta mono");
      meta.textContent =
        "in:" + fmtCompact(inTok) + " out:" + fmtCompact(outTok) +
        (ratio === null ? "" : " (" + pctText(ratio) + ")");
      meta.title =
        "input " + fmtInt(inTok) + " · cache read " + fmtInt(cacheRead) +
        " · cache create " + fmtInt(cacheCreate) + " · output " + fmtInt(outTok);
      if (ratio !== null && ratio < CACHE_WARN_RATIO) meta.classList.add("submeta-warn");
      label.appendChild(meta);
    } else if (sp.status !== "ok") {
      label.appendChild(statusBadge(sp.status));
    }

    const track = el("div", "gantt-track");
    const bar = el("div", "gantt-bar");
    const dur = Math.max(0, sp.end_ms - sp.start_ms);
    if (winDur > 0) {
      const leftPct = Math.max(0, Math.min(100, ((sp.start_ms - winStart) / winDur) * 100));
      const widthPct = Math.max(0.4, Math.min(100 - leftPct, (dur / winDur) * 100));
      bar.style.left = leftPct.toFixed(2) + "%";
      bar.style.width = widthPct.toFixed(2) + "%";
    } else {
      bar.style.left = "0%";
      bar.style.width = "100%";
    }
    bar.style.background = spanColor(sp);
    track.appendChild(bar);

    const durEl = el("div", "span-dur mono", fmtDur(dur));

    row.appendChild(label);
    row.appendChild(track);
    row.appendChild(durEl);
    row.addEventListener("click", (e) => {
      e.stopPropagation();
      selectSpan(sp, row);
    });
    return row;
  }

  // Session-level groups (spans not under any root Turn) share the same
  // error / sub-agent / keyword filters as Turns.
  const otherGroups = otherRoots.map((rootSp) => {
    const subtree = collectSubtree(rootSp.span_id);
    let hasError = false;
    let subagentCount = 0;
    const parts = [];
    for (const item of subtree) {
      const s = item.span;
      if (s.status === "error") hasError = true;
      if (s.kind === "sub_agent") subagentCount++;
      parts.push(s.name || "");
      if (s.billing_turn_id) parts.push(String(s.billing_turn_id));
      if (s.attributes) {
        if (s.attributes["gen_ai.tool.name"]) parts.push(String(s.attributes["gen_ai.tool.name"]));
        if (s.attributes["gen_ai.request.model"]) parts.push(String(s.attributes["gen_ai.request.model"]));
      }
    }
    return { subtree, hasError, subagentCount, searchText: parts.join("\n").toLowerCase() };
  });

  function renderWaterfall() {
    const pane = document.getElementById("waterfall-pane");
    pane.textContent = "";

    const matchesFilters = (t) => {
      if (onlyErrors && !t.hasError) return false;
      if (onlySubagents && t.subagentCount === 0) return false;
      if (searchQuery && !t.searchText.includes(searchQuery)) return false;
      return true;
    };
    let filtered = turnEntries.filter(matchesFilters);
    const filteredOthers = otherGroups.filter(matchesFilters);

    if (sortMode === "dur_desc") {
      filtered = filtered.slice().sort((a, b) => b.durationMs - a.durationMs || a.index - b.index);
    } else if (sortMode === "cache_asc") {
      // Lowest cache hit ratio first so prefix-cache breaks surface immediately;
      // turns without any billed LLM request sink to the bottom.
      filtered = filtered.slice().sort((a, b) => {
        const ra = a.turnCacheRatio;
        const rb = b.turnCacheRatio;
        if (ra === null && rb === null) return a.index - b.index;
        if (ra === null) return 1;
        if (rb === null) return -1;
        return ra - rb || a.index - b.index;
      });
    } else if (sortMode === "output_desc") {
      filtered = filtered.slice().sort((a, b) => b.tokens.output - a.tokens.output || a.index - b.index);
    }

    document.getElementById("match-count").textContent =
      "显示 " + filtered.length + " / " + turnEntries.length + " 轮" +
      (otherGroups.length > 0 ? "（会话级 " + filteredOthers.length + " / " + otherGroups.length + "）" : "");

    if (filtered.length === 0 && filteredOthers.length === 0) {
      pane.appendChild(el("div", "empty-list", "没有匹配的记录"));
      return;
    }

    for (const entry of filtered) {
      const card = el("div", "turn-card");
      const row = el("div", "turn-row");
      const chev = el("span", "chev", "▸");
      row.appendChild(chev);
      row.appendChild(el("span", "turn-id mono", "Turn #" + entry.index));
      row.appendChild(statusBadge(entry.turn.status));
      if (entry.subagentCount > 0) {
        row.appendChild(el("span", "badge badge-sub", "sub:" + entry.subagentCount));
      }
      row.appendChild(el("span", "turn-time mono", fmtShortTime(entry.turn.start_ms) + "–" + fmtShortTime(entry.turn.end_ms)));
      row.appendChild(el("span", "turn-dur mono", fmtDur(entry.durationMs)));
      row.appendChild(el("span", "turn-counts mono", "LLM:" + entry.llmCount + " Tool:" + entry.toolCount));
      if (entry.llmCount > 0) {
        row.appendChild(tokInline([
          ["In:", entry.tokens.input],
          ["Out:", entry.tokens.output]
        ]));
        if (entry.turnCacheRatio !== null) {
          const low = entry.turnCacheRatio < CACHE_WARN_RATIO;
          const ratioBadge = el(
            "span",
            "badge " + (low ? "badge-warn" : "badge-ok") + " mono",
            "Cache:" + pctText(entry.turnCacheRatio)
          );
          ratioBadge.title =
            "Cache Read " + fmtInt(entry.tokens.cacheRead) +
            " / 输入总量 " + fmtInt(entry.tokens.input + entry.tokens.cacheRead + entry.tokens.cacheCreate) +
            (low ? "（低于 80%，疑似缓存失效/重算）" : "（健康）");
          row.appendChild(ratioBadge);
        }
      }

      const preview = (entry.turn.attributes && entry.turn.attributes["mink.turn.user_preview"]) || entry.turn.billing_turn_id || "";
      row.appendChild(el("span", "turn-preview", preview));

      const childrenBox = el("div", "turn-children");
      let rendered = false;

      row.addEventListener("click", () => {
        selectSpan(entry.turn, row);
        const isOpen = card.classList.toggle("expanded");
        chev.textContent = isOpen ? "▾" : "▸";
        if (isOpen && !rendered) {
          rendered = true;
          const winStart = entry.turn.start_ms;
          const winDur = Math.max(0, entry.turn.end_ms - entry.turn.start_ms);
          for (let i = 1; i < entry.subtree.length; i++) {
            childrenBox.appendChild(buildSpanRow(entry.subtree[i], winStart, winDur));
          }
          if (entry.subtree.length <= 1) {
            childrenBox.appendChild(el("div", "empty-list", "该轮无子 Span"));
          }
        }
      });

      card.appendChild(row);
      card.appendChild(childrenBox);
      pane.appendChild(card);
    }

    if (otherGroups.length > 0 && filteredOthers.length > 0) {
      const otherItems = [];
      let minS = Infinity;
      let maxE = 0;
      for (const group of filteredOthers) {
        for (const item of group.subtree) {
          otherItems.push(item);
          minS = Math.min(minS, item.span.start_ms);
          maxE = Math.max(maxE, item.span.end_ms);
        }
      }
      const card = el("div", "turn-card");
      const row = el("div", "turn-row");
      const chev = el("span", "chev", "▸");
      row.appendChild(chev);
      row.appendChild(el("span", "turn-id", "Session-level / Other"));
      row.appendChild(el("span", "badge", otherItems.length + " spans"));
      row.appendChild(el("span", "turn-dur mono", fmtDur(Math.max(0, maxE - minS))));
      const childrenBox = el("div", "turn-children");
      let rendered = false;
      row.addEventListener("click", () => {
        const isOpen = card.classList.toggle("expanded");
        chev.textContent = isOpen ? "▾" : "▸";
        if (isOpen && !rendered) {
          rendered = true;
          const winStart = minS === Infinity ? 0 : minS;
          const winDur = Math.max(0, maxE - winStart);
          for (const item of otherItems) {
            childrenBox.appendChild(buildSpanRow(item, winStart, winDur));
          }
        }
      });
      card.appendChild(row);
      card.appendChild(childrenBox);
      pane.appendChild(card);
    }
  }

  document.getElementById("btn-errors").addEventListener("click", function () {
    onlyErrors = !onlyErrors;
    this.setAttribute("aria-pressed", String(onlyErrors));
    renderWaterfall();
  });
  document.getElementById("btn-subagents").addEventListener("click", function () {
    onlySubagents = !onlySubagents;
    this.setAttribute("aria-pressed", String(onlySubagents));
    renderWaterfall();
  });
  document.getElementById("sort-select").addEventListener("change", function () {
    sortMode = this.value;
    renderWaterfall();
  });
  document.getElementById("search-input").addEventListener("input", function () {
    searchQuery = this.value.trim().toLowerCase();
    renderWaterfall();
  });

  renderWaterfall();
  if (graph.spans.length > 0) {
    selectSpan(graph.spans[0], null);
  }
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SpanKind, SpanStatus, TimingSource, TraceGraph, TraceSpan, TraceSummary};
    use crate::schema::{
        GEN_AI_TOOL_NAME, GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS,
        GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS, GEN_AI_USAGE_INPUT_TOKENS,
        GEN_AI_USAGE_OUTPUT_TOKENS, MINK_TOOL_OUTPUT, MINK_TURN_USER_PREVIEW,
    };
    use mink::runtime::session::TokenUsage;
    use std::collections::BTreeMap;

    #[test]
    fn html_escapes_xss_payloads_and_embeds_roundtrip_json() {
        let xss = "</script><img src=x onerror=alert(1)><!-- comment -->";
        let mut root_attrs = BTreeMap::new();
        root_attrs.insert(MINK_SESSION_TITLE.into(), serde_json::json!(xss));

        let mut turn_attrs = BTreeMap::new();
        turn_attrs.insert(
            MINK_TURN_USER_PREVIEW.into(),
            serde_json::json!(format!("Fix {xss}")),
        );

        let mut tool_attrs = BTreeMap::new();
        tool_attrs.insert(GEN_AI_TOOL_NAME.into(), serde_json::json!("Bash"));
        tool_attrs.insert(MINK_TOOL_OUTPUT.into(), serde_json::json!(xss));

        let graph = TraceGraph {
            trace_id: "0123456789abcdef0123456789abcdef".into(),
            root_session_id: "root_xss".into(),
            root_span_id: "0123456789abcdef".into(),
            spans: vec![
                TraceSpan {
                    span_id: "0123456789abcdef".into(),
                    parent_span_id: None,
                    session_id: "root_xss".into(),
                    billing_turn_id: None,
                    depth: 0,
                    kind: SpanKind::Session,
                    name: "root".into(),
                    start_ms: 1000,
                    end_ms: 5000,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Error,
                    attributes: root_attrs,
                },
                TraceSpan {
                    span_id: "1111111111111111".into(),
                    parent_span_id: Some("0123456789abcdef".into()),
                    session_id: "root_xss".into(),
                    billing_turn_id: Some("turn-1".into()),
                    depth: 0,
                    kind: SpanKind::Turn,
                    name: "Turn:turn-1".into(),
                    start_ms: 1000,
                    end_ms: 3000,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Ok,
                    attributes: turn_attrs,
                },
                TraceSpan {
                    span_id: "2222222222222222".into(),
                    parent_span_id: Some("1111111111111111".into()),
                    session_id: "root_xss".into(),
                    billing_turn_id: Some("turn-1".into()),
                    depth: 0,
                    kind: SpanKind::ToolCall,
                    name: "Bash".into(),
                    start_ms: 1100,
                    end_ms: 2000,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Error,
                    attributes: tool_attrs,
                },
                TraceSpan {
                    span_id: "3333333333333333".into(),
                    parent_span_id: Some("2222222222222222".into()),
                    session_id: "sub_1".into(),
                    billing_turn_id: None,
                    depth: 1,
                    kind: SpanKind::SubAgent,
                    name: "SubAgent:sub_1".into(),
                    start_ms: 1200,
                    end_ms: 1900,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Ok,
                    attributes: BTreeMap::new(),
                },
                TraceSpan {
                    span_id: "4444444444444444".into(),
                    parent_span_id: Some("3333333333333333".into()),
                    session_id: "sub_2".into(),
                    billing_turn_id: None,
                    depth: 2,
                    kind: SpanKind::SubAgent,
                    name: "SubAgent:sub_2".into(),
                    start_ms: 1300,
                    end_ms: 1800,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Ok,
                    attributes: BTreeMap::new(),
                },
            ],
            summary: TraceSummary {
                session_count: 1,
                turn_count: 1,
                tool_call_count: 1,
                subagent_count: 2,
                error_count: 2,
                total_duration_ms: 4000,
                tokens: TokenUsage::default(),
                ..TraceSummary::default()
            },
        };

        let html = to_html(&graph).unwrap();
        assert!(html.starts_with("<!doctype html>"));
        assert!(!html.contains("<img src=x onerror=alert(1)>"));
        assert!(!html.contains("<!-- comment -->"));
        // Frontend regressions: error column style, session-level group filtering,
        // and a dedicated Errors KPI card.
        assert!(html.contains(".text-danger"));
        assert!(html.contains("otherGroups.filter(matchesFilters)"));
        assert!(html.contains("错误数 (Errors)"));

        let marker = r#"<script id="mink-trace-data" type="application/json">"#;
        let start = html.find(marker).expect("data script tag") + marker.len();
        let end = html[start..].find("</script>").expect("closing script tag") + start;
        let json_slice = &html[start..end];
        assert!(!json_slice.contains("</script>"));
        assert!(!json_slice.contains("<!--"));

        let decoded: TraceGraph = serde_json::from_str(json_slice).unwrap();
        assert_eq!(decoded.spans.len(), 5);
        assert_eq!(
            decoded.spans[2].attributes[MINK_TOOL_OUTPUT],
            serde_json::json!(xss)
        );
    }

    #[test]
    fn html_exposes_token_and_cache_frontend_controls() {
        let mut root_attrs = BTreeMap::new();
        root_attrs.insert(MINK_SESSION_TITLE.into(), serde_json::json!("cache"));

        let mut llm_attrs = BTreeMap::new();
        llm_attrs.insert(
            GEN_AI_USAGE_INPUT_TOKENS.into(),
            serde_json::json!(6_880_000u64),
        );
        llm_attrs.insert(
            GEN_AI_USAGE_OUTPUT_TOKENS.into(),
            serde_json::json!(1_590_000u64),
        );
        llm_attrs.insert(
            GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS.into(),
            serde_json::json!(1_030_000_000u64),
        );
        llm_attrs.insert(
            GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS.into(),
            serde_json::json!(0u64),
        );

        let graph = TraceGraph {
            trace_id: "0123456789abcdef0123456789abcdef".into(),
            root_session_id: "root_cache".into(),
            root_span_id: "0123456789abcdef".into(),
            spans: vec![
                TraceSpan {
                    span_id: "0123456789abcdef".into(),
                    parent_span_id: None,
                    session_id: "root_cache".into(),
                    billing_turn_id: None,
                    depth: 0,
                    kind: SpanKind::Session,
                    name: "root".into(),
                    start_ms: 1000,
                    end_ms: 5000,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Ok,
                    attributes: root_attrs,
                },
                TraceSpan {
                    span_id: "1111111111111111".into(),
                    parent_span_id: Some("0123456789abcdef".into()),
                    session_id: "root_cache".into(),
                    billing_turn_id: Some("turn-1".into()),
                    depth: 0,
                    kind: SpanKind::Turn,
                    name: "Turn:turn-1".into(),
                    start_ms: 1000,
                    end_ms: 3000,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Ok,
                    attributes: BTreeMap::new(),
                },
                TraceSpan {
                    span_id: "2222222222222222".into(),
                    parent_span_id: Some("1111111111111111".into()),
                    session_id: "root_cache".into(),
                    billing_turn_id: Some("turn-1".into()),
                    depth: 0,
                    kind: SpanKind::LlmRequest,
                    name: "LLM:deepseek-chat".into(),
                    start_ms: 1100,
                    end_ms: 2000,
                    timing_source: TimingSource::Observed,
                    status: SpanStatus::Ok,
                    attributes: llm_attrs,
                },
            ],
            summary: TraceSummary {
                session_count: 1,
                turn_count: 1,
                llm_request_count: 1,
                total_duration_ms: 4000,
                tokens: TokenUsage {
                    input_tokens: 6_880_000,
                    output_tokens: 1_590_000,
                    cache_read_tokens: 1_030_000_000,
                    cache_creation_tokens: 0,
                },
                cache_hit_ratio: Some(1_030_000_000.0 / 1_036_880_000.0),
                ..TraceSummary::default()
            },
        };

        let html = to_html(&graph).unwrap();
        // Token usage stays in the embedded payload for the frontend to aggregate.
        assert!(html.contains("1030000000"));
        // 1. Split KPI cards: cache ratio highlighted, In/Out separated from cache reads.
        assert!(html.contains("缓存命中率 (Cache)"));
        assert!(html.contains("输入 / 输出 Token"));
        assert!(html.contains("含缓存总输入 "));
        assert!(html.contains(".kpi-hit .kpi-value"));
        assert!(html.contains("function fmtCompact"));
        assert!(html.contains("span.title = fmtInt(n) + \" tokens\""));
        // 2. Per-turn token rollup with a <80% cache-ratio warning badge.
        assert!(html.contains("turnCacheRatio"));
        assert!(html.contains("const CACHE_WARN_RATIO = 0.8;"));
        assert!(html.contains("badge-warn"));
        // 3. Per-request exact hit ratio replaces the merged in->out figure.
        assert!(!html.contains("\"->\""));
        assert!(html.contains("submeta-warn"));
        // 4. LLM-specific sort modes.
        assert!(html.contains(r#"<option value="cache_asc">"#));
        assert!(html.contains(r#"<option value="output_desc">"#));
        // Layout guards: token metrics must stay inside their own box at narrow
        // widths instead of bleeding past the KPI card / turn row borders.
        assert!(html.contains("minmax(min(100%, 250px), 1fr)"));
        assert!(html.contains(".kpi-card .tok-inline { white-space: normal; }"));
        assert!(
            html.contains(".tok-num { font-variant-numeric: tabular-nums; white-space: nowrap; }")
        );
        assert!(html.contains("@media (max-width: 720px)"));
        assert!(html.contains(r#"http-equiv="Content-Security-Policy""#));
        assert!(html.contains("const visited = new Set();"));
        assert!(html.contains("sum.unattributed_tokens.cache_read_tokens"));
        assert!(html.contains("sum.unattributed_tokens.cache_creation_tokens"));
    }

    #[test]
    fn html_script_escapes_ampersand_and_gt() {
        let mut attrs = BTreeMap::new();
        attrs.insert(MINK_TOOL_OUTPUT.into(), serde_json::json!("a > b & c < d"));
        let graph = TraceGraph {
            trace_id: "0123456789abcdef0123456789abcdef".into(),
            root_session_id: "root_escape".into(),
            root_span_id: "0123456789abcdef".into(),
            spans: vec![TraceSpan {
                span_id: "0123456789abcdef".into(),
                parent_span_id: None,
                session_id: "root_escape".into(),
                billing_turn_id: None,
                depth: 0,
                kind: SpanKind::Session,
                name: "root".into(),
                start_ms: 1000,
                end_ms: 2000,
                timing_source: TimingSource::Observed,
                status: SpanStatus::Ok,
                attributes: attrs,
            }],
            summary: TraceSummary::default(),
        };
        let html = to_html(&graph).unwrap();
        let marker = r#"<script id="mink-trace-data" type="application/json">"#;
        let start = html.find(marker).unwrap() + marker.len();
        let end = html[start..].find("</script>").unwrap() + start;
        let slice = &html[start..end];
        assert!(slice.contains(r"\u003e"));
        assert!(slice.contains(r"\u0026"));
        assert!(slice.contains(r"\u003c"));
        let decoded: TraceGraph = serde_json::from_str(slice).unwrap();
        assert_eq!(
            decoded.spans[0].attributes[MINK_TOOL_OUTPUT],
            serde_json::json!("a > b & c < d")
        );
    }
}
