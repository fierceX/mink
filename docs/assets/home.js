(() => {
  const $ = (selector, root = document) => root.querySelector(selector);
  const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];
  const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  /* Reading progress */
  const progress = $(".scroll-progress span");
  let ticking = false;
  const updateProgress = () => {
    ticking = false;
    if (!progress) return;
    const max = document.documentElement.scrollHeight - window.innerHeight;
    const ratio = max > 0 ? Math.min(1, Math.max(0, window.scrollY / max)) : 0;
    progress.style.width = `${ratio * 100}%`;
  };
  const scheduleProgress = () => {
    if (ticking) return;
    ticking = true;
    requestAnimationFrame(updateProgress);
  };
  window.addEventListener("scroll", scheduleProgress, { passive: true });
  window.addEventListener("resize", scheduleProgress, { passive: true });
  updateProgress();

  /* Reveal sections without hiding content when JS is unavailable. */
  if (!reduceMotion && "IntersectionObserver" in window) {
    const revealTargets = $$(".surfaces-side, .surfaces-stage, .context-side, .context-stage, .trace-side, .trace-plate, .operator-side, .operator-evidence, .phone-side, .phone-stage, .peers-side, .peers-stage, .metrics-head, .metric-groups");
    for (const target of revealTargets) {
      target.classList.add("reveal");
      if (target.matches(".surfaces-stage, .phone-stage, .context-stage")) target.classList.add("from-left");
      if (target.matches(".operator-evidence, .trace-plate, .peers-stage")) target.classList.add("from-right");
    }
    const revealObserver = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) continue;
        entry.target.classList.add("is-visible");
        revealObserver.unobserve(entry.target);
      }
    }, { rootMargin: "0px 0px -8% 0px", threshold: 0.04 });
    for (const target of revealTargets) revealObserver.observe(target);
  }

  /* Nav scroll spy */
  const navLinks = $$(".nav-links a[data-nav]");
  const navSections = navLinks.map((link) => document.querySelector(link.getAttribute("href"))).filter(Boolean);
  if ("IntersectionObserver" in window && navSections.length) {
    const navObserver = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) continue;
        for (const link of navLinks) {
          const active = link.getAttribute("href") === `#${entry.target.id}`;
          link.classList.toggle("is-active", active);
          if (active) link.setAttribute("aria-current", "location");
          else link.removeAttribute("aria-current");
        }
      }
    }, { rootMargin: "-18% 0px -62% 0px", threshold: 0 });
    for (const section of navSections) navObserver.observe(section);
  }

  /* Hero cards: hovering or focusing a card draws it out of the stack. */
  const heroStage = $(".hero-stage");
  if (heroStage) {
    const cards = $$(".hero-card", heroStage);
    const setDrawn = (card) => {
      for (const item of cards) item.classList.toggle("is-drawn", item === card);
      heroStage.classList.toggle("has-drawn", Boolean(card));
    };
    const focusedCard = () => (document.activeElement instanceof Element ? document.activeElement.closest(".hero-card") : null);
    for (const card of cards) {
      card.addEventListener("pointerenter", () => setDrawn(card));
      card.addEventListener("focus", () => setDrawn(card));
    }
    heroStage.addEventListener("pointerleave", () => setDrawn(focusedCard()));
    heroStage.addEventListener("focusout", (event) => {
      if (!(event.relatedTarget instanceof Node) || !heroStage.contains(event.relatedTarget)) setDrawn(null);
    });
  }

  /* Sticky stages: window (01), phone (03), and context projection (04) */
  function setupStage({ key, steps, strip, data, apply }) {
    if (!steps.length) return;
    const wide = window.matchMedia("(min-width: 901px)");
    let index = -1;
    let scrolling = false;
    let scrollTimer = 0;
    let stageTicking = false;

    function select(next, { focus = false, scroll = false } = {}) {
      const item = data[next];
      if (!item || (next === index && !focus)) return;
      index = next;
      for (const step of steps) {
        const selected = Number(step.dataset[key]) === next;
        step.classList.toggle("is-active", selected);
        step.setAttribute("aria-pressed", String(selected));
        if (selected && focus) step.focus();
      }
      if (strip) strip.style.transform = `translateX(-${next * 100}%)`;
      apply(item);
      if (scroll && wide.matches) {
        scrolling = true;
        clearTimeout(scrollTimer);
        scrollTimer = setTimeout(() => { scrolling = false; sync(); }, 1200);
        steps[next].scrollIntoView({ behavior: reduceMotion ? "auto" : "smooth", block: "center" });
      }
    }

    function sync() {
      stageTicking = false;
      if (!wide.matches || scrolling) return;
      // A click centres the step in the scrollport below the sticky header
      // (html { scroll-padding-top }), so that same centre is the activation line.
      const pad = parseFloat(getComputedStyle(document.documentElement).scrollPaddingTop) || 0;
      const line = pad + (window.innerHeight - pad) / 2;
      let next = 0;
      for (const step of steps) {
        if (step.getBoundingClientRect().top <= line) next = Number(step.dataset[key]);
      }
      select(next);
    }
    function scheduleSync() {
      if (stageTicking) return;
      stageTicking = true;
      requestAnimationFrame(sync);
    }

    for (const step of steps) {
      step.addEventListener("click", () => select(Number(step.dataset[key]), { scroll: true }));
      step.addEventListener("keydown", (event) => {
        if (!["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End"].includes(event.key)) return;
        event.preventDefault();
        const current = Number(step.dataset[key]);
        const forward = event.key === "ArrowRight" || event.key === "ArrowDown";
        const next = event.key === "Home"
          ? 0
          : event.key === "End"
            ? data.length - 1
            : (current + (forward ? 1 : -1) + data.length) % data.length;
        select(next, { focus: true, scroll: true });
      });
    }
    window.addEventListener("scroll", scheduleSync, { passive: true });
    window.addEventListener("resize", scheduleSync);
    window.addEventListener("scrollend", () => {
      if (!scrolling) return;
      scrolling = false;
      clearTimeout(scrollTimer);
      scheduleSync();
    });
    select(0);
  }

  const surfacesLabel = $("#surfaces-label");
  const surfacesNote = $("#surfaces-note");
  setupStage({
    key: "surface",
    steps: $$(".surfaces-step"),
    strip: $(".surfaces-strip"),
    data: [
      { label: "01 · 终端发起", note: "真实终端 · mink --tui" },
      { label: "02 · 浏览器接手", note: "真实工作台 · mink-server" },
    ],
    apply: (item) => {
      if (surfacesLabel) surfacesLabel.textContent = item.label;
      if (surfacesNote) surfacesNote.textContent = item.note;
    },
  });

  const phoneLabel = $("#phone-caption-label");
  setupStage({
    key: "phone",
    steps: $$(".phone-step"),
    strip: $(".phone-strip"),
    data: [
      { label: "01 · 拉取代码" },
      { label: "02 · 高质量 PDF" },
      { label: "03 · 文件视图" },
      { label: "04 · 手机预览" },
      { label: "05 · 轨迹与缓存" },
    ],
    apply: (item) => {
      if (phoneLabel) phoneLabel.textContent = item.label;
    },
  });

  const peersLabel = $("#peers-label");
  const peersNote = $("#peers-note");
  const peersCaption = $("#peers-caption");
  setupStage({
    key: "peers",
    steps: $$(".peers-step"),
    strip: $(".peers-strip"),
    data: [
      {
        label: "01 · 指纹配对与最小权限",
        note: "真实界面 · 设备互联与目录授权",
        caption: "同一套面板管理局域网直连与跨网设备：整机控制与按目录远程执行独立开关，可精确控制每个共享目录的读写与命令权限。",
      },
      {
        label: "02 · 会话动态挂载",
        note: "真实工作台 · 多端工作区协同",
        caption: "顶栏热挂载多台设备的共享目录，模型通过 MountRead / MountExec / MountTransfer 跨端执行并自动复用目录所在端宿主后端，右侧文件树同步切换根目录。",
      },
      {
        label: "03 · 多组中继与自动回切",
        note: "真实界面 · 独立中继管理页",
        caption: "最多保存 16 组、并发启用 4 组自建中继，按 RTT 自动择优或指定优先，支持增量推送同步与防自锁确认；回到内网自动回切直连。",
      },
    ],
    apply: (item) => {
      if (peersLabel) peersLabel.textContent = item.label;
      if (peersNote) peersNote.textContent = item.note;
      if (peersCaption) peersCaption.textContent = item.caption;
    },
  });

  const projectionCard = $("#projection-card");
  const projectionHeading = $("#projection-heading");
  const tokenCount = $("#token-count");
  const omitCount = $("#omit-count");
  const windowBar = $("#window-bar");
  const projectionFootCopy = $("#projection-foot-copy");
  setupStage({
    key: "context",
    steps: $$(".context-step"),
    strip: null,
    data: [
      {
        projected: false,
        heading: "完整历史",
        tokens: "212K",
        omit: "0%",
        bar: "100%",
        foot: "所有工具调用与旧消息都在当前窗口里。",
      },
      {
        projected: true,
        heading: "投影视图",
        tokens: "15.9K",
        omit: "92.5%",
        bar: "7.5%",
        foot: "已折叠 3 条旧过程，只保留用户指令、计划与最近尾部；完整历史仍在磁盘可随时回读。",
      },
    ],
    apply: (item) => {
      if (projectionCard) projectionCard.classList.toggle("is-projected", item.projected);
      if (projectionHeading) projectionHeading.textContent = item.heading;
      if (tokenCount) tokenCount.textContent = item.tokens;
      if (omitCount) omitCount.textContent = item.omit;
      if (windowBar) windowBar.style.width = item.bar;
      if (projectionFootCopy) projectionFootCopy.textContent = item.foot;
    },
  });

  /* Quick start tabs */
  const startTabs = $$(".start-tab");
  if (startTabs.length) {
    const activateTab = (tab, { focus = false } = {}) => {
      for (const item of startTabs) {
        const active = item === tab;
        item.classList.toggle("is-active", active);
        item.setAttribute("aria-selected", String(active));
        const panel = document.getElementById(item.getAttribute("aria-controls") || "");
        if (panel) panel.hidden = !active;
      }
      if (focus) tab.focus();
    };
    for (const tab of startTabs) {
      tab.addEventListener("click", () => activateTab(tab));
      tab.addEventListener("keydown", (event) => {
        if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
        event.preventDefault();
        const i = startTabs.indexOf(tab);
        const next = event.key === "Home"
          ? 0
          : event.key === "End"
            ? startTabs.length - 1
            : (i + (event.key === "ArrowRight" ? 1 : -1) + startTabs.length) % startTabs.length;
        activateTab(startTabs[next], { focus: true });
      });
    }
  }

  /* Inline copy buttons on homepage (#start, #trace) */
  const copyToast = $("#copy-toast");
  let copyToastTimer = 0;
  const flashToast = (text) => {
    if (!copyToast) return;
    copyToast.textContent = text;
    copyToast.hidden = false;
    clearTimeout(copyToastTimer);
    copyToastTimer = setTimeout(() => { copyToast.hidden = true; }, 2200);
  };
  for (const button of $$(".inline-copy[data-copy]")) {
    button.addEventListener("click", async () => {
      const text = button.dataset.copy || "";
      let copied = false;
      try {
        await navigator.clipboard.writeText(text);
        copied = true;
      } catch (_) {
        const area = document.createElement("textarea");
        area.value = text;
        area.style.cssText = "position:fixed;left:-9999px;top:0";
        document.body.appendChild(area);
        try {
          area.select();
          copied = document.execCommand("copy");
        } catch (_) {
          copied = false;
        } finally {
          area.remove();
        }
      }
      if (copied) {
        const label = button.dataset.copyLabel || button.textContent;
        button.dataset.copyLabel = label;
        button.textContent = "已复制 ✓";
        button.classList.add("copied");
        setTimeout(() => {
          button.textContent = label;
          button.classList.remove("copied");
        }, 1600);
        flashToast("命令已复制");
      } else {
        flashToast("复制失败，请手动选择复制");
      }
    });
  }
})();
