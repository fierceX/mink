/* Same-page docs reader: #docs/<path> opens a document from manifest.json in an overlay,
   so documentation links never leave this page. Markdown, heading ids and link resolution
   come from the same vendor files and docs-shared.js the repository checker uses. */
(() => {
  const view = document.getElementById("docs-view");
  const content = document.getElementById("docs-content");
  if (!view || !content) return;

  const titleEl = document.getElementById("docs-title");
  const sourceEl = document.getElementById("docs-source");
  const pagerEl = document.getElementById("docs-pager");
  const backEl = document.getElementById("docs-back");
  const topbar = view.querySelector(".docs-topbar");
  const main = document.getElementById("doc-main");
  const sidebar = document.getElementById("doc-sidebar");
  const navEl = document.getElementById("doc-navigation");
  const filterInput = document.getElementById("doc-filter");
  const backdrop = document.getElementById("doc-nav-backdrop");
  const navToggle = document.getElementById("doc-nav-toggle");
  const tocToggle = document.getElementById("doc-toc-toggle");
  const tocPanel = document.getElementById("doc-toc-panel");
  const tocList = document.getElementById("doc-toc-list");
  const toast = document.getElementById("copy-toast");

  const homeTitle = document.title;
  const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  // Addresses published by earlier versions of the site.
  const LEGACY_DOCS = { "#replay": "guides/collaboration.md", "#guidance": "guides/collaboration.md" };
  const LEGACY_SECTIONS = { "#usages": "surfaces", "#features": "context", "#hmos": "phone", "#home": "top" };
  let manifest = null;
  let manifestPromise = null;
  let generation = 0;
  let currentPath = null;
  let tocEntries = [];
  let navReturnFocus = null;
  let toastTimer = 0;

  const loadManifest = () => {
    if (!manifestPromise) {
      manifestPromise = fetch("manifest.json")
        .then((response) => {
          if (!response.ok) throw new Error(`HTTP ${response.status}`);
          return response.json();
        })
        .then((entries) => {
          manifest = entries;
          return entries;
        })
        .catch((error) => {
          manifestPromise = null;
          throw error;
        });
    }
    return manifestPromise;
  };

  const githubUrl = (entry) => `https://github.com/fierceX/mink/blob/main/${entry ? entry.source : "docs/start/overview.md"}`;
  const routeHash = (path, anchor) => `#docs/${encodeURI(path)}${anchor ? `#${encodeURIComponent(anchor)}` : ""}`;
  const findInContent = (id) => content.querySelector(`#${CSS.escape(id)}`);

  const scrollToTarget = (target) => {
    const offset = (topbar ? topbar.offsetHeight : 58) + 14;
    const top = target.getBoundingClientRect().top + view.scrollTop - offset;
    view.scrollTo({ top: Math.max(0, top), behavior: reduceMotion ? "auto" : "smooth" });
  };

  function showToast(text) {
    if (!toast) return;
    toast.textContent = text;
    toast.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { toast.hidden = true; }, 2500);
  }

  async function copyText(text, button) {
    let copied = false;
    try {
      await navigator.clipboard.writeText(text);
      copied = true;
    } catch (_) {
      const active = document.activeElement;
      const selection = window.getSelection();
      const ranges = Array.from({ length: selection?.rangeCount || 0 }, (_, index) => selection.getRangeAt(index).cloneRange());
      const area = document.createElement("textarea");
      area.value = text;
      area.style.cssText = "position:fixed;left:-9999px;top:0";
      area.setAttribute("aria-hidden", "true");
      document.body.appendChild(area);
      try {
        area.select();
        copied = document.execCommand("copy");
      } catch (_) {
        copied = false;
      } finally {
        area.remove();
        active?.focus({ preventScroll: true });
        selection?.removeAllRanges();
        ranges.forEach((range) => selection?.addRange(range));
      }
    }
    if (copied) {
      const label = button.dataset.copyLabel || button.textContent;
      button.dataset.copyLabel = label;
      button.textContent = "已复制 ✓";
      setTimeout(() => { button.textContent = label; }, 1800);
      showToast("代码已复制");
    } else {
      showToast("复制失败，请手动选择代码复制");
    }
  }

  function renderNavigation() {
    if (!navEl || !manifest) return;
    navEl.replaceChildren();
    const query = (filterInput?.value || "").trim().toLowerCase();
    const filtered = query
      ? manifest.filter((item) => `${item.title} ${item.description} ${item.group} ${item.path}`.toLowerCase().includes(query))
      : manifest;
    if (!filtered.length) {
      const empty = document.createElement("p");
      empty.className = "doc-search-empty";
      empty.textContent = "没有匹配的文档";
      navEl.append(empty);
      return;
    }
    const currentGroup = manifest.find((entry) => entry.path === currentPath)?.group;
    for (const group of new Set(filtered.map((entry) => entry.group))) {
      const tree = document.createElement("details");
      tree.className = "doc-tree";
      tree.open = Boolean(query) || group === currentGroup;
      const title = document.createElement("summary");
      title.className = "group";
      title.textContent = group;
      tree.append(title);
      for (const entry of filtered.filter((item) => item.group === group)) {
        const link = document.createElement("a");
        link.textContent = entry.title;
        link.href = `#docs/${encodeURI(entry.path)}`;
        link.dataset.path = entry.path;
        link.classList.toggle("active", entry.path === currentPath);
        if (entry.path === currentPath) link.setAttribute("aria-current", "page");
        tree.append(link);
      }
      navEl.append(tree);
    }
  }

  function renderPager(path) {
    pagerEl.replaceChildren();
    const index = manifest.findIndex((entry) => entry.path === path);
    for (const [entry, label] of [[manifest[index - 1], "上一篇"], [manifest[index + 1], "下一篇"]]) {
      if (!entry) continue;
      const link = document.createElement("a");
      link.className = "text-link";
      link.href = `#docs/${encodeURI(entry.path)}`;
      link.textContent = `${label} · ${entry.title} →`;
      pagerEl.append(link);
    }
  }

  function updateTocActive() {
    if (!tocList) return;
    let current = tocEntries.length ? 0 : -1;
    tocEntries.forEach((entry, index) => {
      const heading = findInContent(entry.id);
      if (heading && heading.getBoundingClientRect().top <= 100) current = index;
    });
    tocList.querySelectorAll("a").forEach((link, index) => {
      link.classList.toggle("active", index === current);
      if (index === current) link.setAttribute("aria-current", "location");
      else link.removeAttribute("aria-current");
    });
  }

  function jumpTo(id) {
    const target = findInContent(id);
    if (!target) return;
    scrollToTarget(target);
    if (currentPath) history.replaceState(null, "", routeHash(currentPath, target.id));
    updateTocActive();
  }

  function renderToc() {
    tocEntries = [];
    if (!tocPanel || !tocList) return;
    tocPanel.classList.remove("has-toc");
    tocList.replaceChildren();
    const items = [...content.querySelectorAll("h2, h3")].map((heading) => ({
      id: heading.id,
      text: heading.textContent.replace(/^\s*#\s*/, "").trim(),
      level: Number(heading.tagName[1]),
    }));
    if (!items.length) return;
    for (const item of items) {
      const row = document.createElement("li");
      const link = document.createElement("a");
      link.href = `#${encodeURIComponent(item.id)}`;
      link.className = `level-${item.level}`;
      link.textContent = item.text;
      link.addEventListener("click", (event) => {
        event.preventDefault();
        jumpTo(item.id);
      });
      row.append(link);
      tocList.append(row);
    }
    tocEntries = items;
    tocPanel.classList.add("has-toc");
  }

  function decorateCodeBlock(codeEl) {
    const pre = codeEl.parentElement;
    if (pre.closest(".code-frame")) return;
    const rawCode = codeEl.textContent;
    let language = [...codeEl.classList].find((name) => name.startsWith("language-"))?.slice("language-".length) || "";
    if (typeof window.hljs !== "undefined") {
      try { window.hljs.highlightElement(codeEl); } catch (_) { /* keep plain */ }
    }
    if (!language) language = codeEl.className.match(/language-([\w+-]+)/)?.[1] || "text";

    const frame = document.createElement("div");
    frame.className = "code-frame";
    const head = document.createElement("div");
    head.className = "code-head";
    const lang = document.createElement("span");
    lang.className = "code-lang";
    lang.textContent = language;
    const copy = document.createElement("button");
    copy.className = "code-copy";
    copy.type = "button";
    copy.textContent = "复制";
    copy.addEventListener("click", () => copyText(rawCode, copy));
    head.append(lang, copy);
    pre.before(frame);
    frame.append(head, pre);
  }

  function decorate(entry) {
    const siteBase = new URL("./", location.href);
    for (const el of content.querySelectorAll("a[href], img[src]")) {
      const attr = el.tagName === "IMG" ? "src" : "href";
      const href = el.getAttribute(attr);
      if (!href || href.startsWith("#")) continue;
      el.setAttribute(attr, window.MinkDocs.resolveLink(entry.source, href, manifest, siteBase).href);
    }
    const headings = content.querySelectorAll("h1, h2, h3, h4, h5, h6");
    window.MinkDocs.assignHeadingIds(headings);
    for (const heading of headings) {
      const anchor = document.createElement("a");
      anchor.className = "heading-anchor";
      anchor.href = `#${encodeURIComponent(heading.id)}`;
      anchor.setAttribute("aria-label", `跳转到 ${heading.textContent}`);
      anchor.textContent = "#";
      heading.prepend(anchor);
    }
    // In-document anchors scroll inside the overlay instead of leaving the reader.
    for (const link of content.querySelectorAll('a[href^="#"]:not([href^="#docs/"])')) {
      link.addEventListener("click", (event) => {
        event.preventDefault();
        const raw = decodeURIComponent(link.getAttribute("href").slice(1));
        if (!raw) return;
        const target = findInContent(raw) || findInContent(window.MinkDocs.slugifyHeading(raw));
        if (target) jumpTo(target.id);
      });
    }
    for (const code of content.querySelectorAll("pre > code")) decorateCodeBlock(code);
    for (const table of content.querySelectorAll("table")) {
      const frame = document.createElement("div");
      frame.className = "docs-table";
      table.before(frame);
      frame.append(table);
    }
    renderToc();
  }

  function toggleSidebar(force) {
    if (!sidebar || !navToggle || !backdrop) return;
    const open = typeof force === "boolean" ? force : !view.classList.contains("sidebar-open");
    if (open && window.innerWidth > 820) return;
    const wasOpen = view.classList.contains("sidebar-open");
    if (open) navReturnFocus = document.activeElement;
    view.classList.toggle("sidebar-open", open);
    navToggle.setAttribute("aria-expanded", String(open));
    backdrop.hidden = !open;
    sidebar.toggleAttribute("aria-modal", open);
    if (open) sidebar.setAttribute("role", "dialog");
    else sidebar.removeAttribute("role");
    for (const el of [topbar, main, tocPanel]) if (el) el.inert = open;
    document.body.classList.toggle("doc-nav-open", open);
    if (open) sidebar.querySelector("button")?.focus();
    else if (wasOpen) navReturnFocus?.focus({ preventScroll: true });
  }

  function toggleToc(force) {
    if (!tocPanel || !tocToggle) return;
    const open = typeof force === "boolean" ? force : !tocPanel.classList.contains("toc-open");
    tocPanel.classList.toggle("toc-open", open);
    tocToggle.setAttribute("aria-expanded", String(open));
  }

  async function open(path, anchor) {
    const ticket = ++generation;
    view.hidden = false;
    document.body.classList.add("docs-open");
    content.innerHTML = '<p class="docs-status">加载中…</p>';
    pagerEl.replaceChildren();
    titleEl.textContent = "文档";
    try {
      const entries = await loadManifest();
      if (ticket !== generation) return;
      const entry = entries.find((item) => item.path === path);
      if (!entry) {
        currentPath = null;
        renderNavigation();
        content.innerHTML = "<h1>文档不存在</h1><p>此地址不在公开文档清单中。</p>";
        sourceEl.href = githubUrl(null);
        view.scrollTo({ top: 0 });
        return;
      }
      currentPath = path;
      titleEl.textContent = entry.title;
      sourceEl.href = githubUrl(entry);
      toggleSidebar(false);
      toggleToc(false);
      renderNavigation();
      const response = await fetch(path);
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const markdown = await response.text();
      if (ticket !== generation) return;
      if (typeof window.marked === "undefined") throw new Error("marked 未加载");
      content.innerHTML = window.marked.parse(markdown, { breaks: true });
      decorate(entry);
      renderPager(path);
      document.title = `${entry.title} · Mink 文档`;
      const target = anchor ? findInContent(anchor) || findInContent(window.MinkDocs.slugifyHeading(anchor)) : null;
      view.scrollTo({ top: 0 });
      if (target) scrollToTarget(target);
      content.focus({ preventScroll: true });
      updateTocActive();
    } catch (error) {
      if (ticket !== generation) return;
      content.innerHTML = `<h1>加载失败</h1><p>${error.message}</p>`;
    }
  }

  function close() {
    generation += 1;
    toggleSidebar(false);
    view.hidden = true;
    document.body.classList.remove("docs-open");
    document.title = homeTitle;
  }

  function leave() {
    // Back to the homepage where the reader was opened, without jumping to the top.
    history.pushState(null, "", location.pathname + location.search);
    close();
  }

  function route() {
    const hash = location.hash;
    if (hash.startsWith("#docs/")) {
      try {
        const [path, anchor] = hash.slice(6).split("#").map(decodeURIComponent);
        open(path, anchor || null);
      } catch (_) {
        close();
      }
      return;
    }
    if (LEGACY_DOCS[hash]) {
      const path = LEGACY_DOCS[hash];
      history.replaceState(null, "", routeHash(path));
      open(path, null);
      return;
    }
    close();
    const section = LEGACY_SECTIONS[hash];
    if (!section) return;
    history.replaceState(null, "", `#${section}`);
    if (section === "top") window.scrollTo({ top: 0, behavior: reduceMotion ? "auto" : "smooth" });
    else document.getElementById(section)?.scrollIntoView({ behavior: reduceMotion ? "auto" : "smooth", block: "start" });
  }

  backEl?.addEventListener("click", (event) => {
    event.preventDefault();
    leave();
  });
  navToggle?.addEventListener("click", () => toggleSidebar());
  backdrop?.addEventListener("click", () => toggleSidebar(false));
  sidebar?.querySelector(".doc-nav-close")?.addEventListener("click", () => toggleSidebar(false));
  tocToggle?.addEventListener("click", () => toggleToc());
  filterInput?.addEventListener("input", () => renderNavigation());
  document.addEventListener("keydown", (event) => {
    if (view.hidden) return;
    if ((event.key === "k" && (event.metaKey || event.ctrlKey)) || (event.key === "/" && !event.metaKey && !event.ctrlKey && !event.altKey && document.activeElement?.tagName !== "INPUT" && document.activeElement?.tagName !== "TEXTAREA")) {
      if (filterInput) {
        event.preventDefault();
        if (window.innerWidth <= 820 && !view.classList.contains("sidebar-open")) toggleSidebar(true);
        filterInput.focus();
        filterInput.select();
        return;
      }
    }
    if (event.key === "Escape" && document.activeElement === filterInput) {
      event.preventDefault();
      if (filterInput.value) {
        filterInput.value = "";
        renderNavigation();
      } else {
        filterInput.blur();
      }
      return;
    }
    if (view.classList.contains("sidebar-open")) {
      if (event.key === "Escape") {
        event.preventDefault();
        toggleSidebar(false);
        return;
      }
      if (event.key === "Tab") {
        const items = [...sidebar.querySelectorAll("button, input, summary, details[open] a")];
        const first = items[0];
        const last = items.at(-1);
        if (event.shiftKey && document.activeElement === first) {
          event.preventDefault();
          last?.focus();
        } else if (!event.shiftKey && document.activeElement === last) {
          event.preventDefault();
          first?.focus();
        }
      }
      return;
    }
    if (event.key === "Escape") leave();
  });
  window.addEventListener("resize", () => {
    if (window.innerWidth > 820) toggleSidebar(false);
  });
  let ticking = false;
  view.addEventListener("scroll", () => {
    if (ticking) return;
    ticking = true;
    requestAnimationFrame(() => {
      ticking = false;
      updateTocActive();
    });
  }, { passive: true });
  window.addEventListener("hashchange", route);
  route();
})();
