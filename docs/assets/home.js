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

  /* Reveal sections without hiding content when JS is unavailable.
     Evidence plates slide in from the side they sit on. */
  if (!reduceMotion && "IntersectionObserver" in window) {
    const revealTargets = $$(".surfaces-side, .surfaces-stage, .projection-card, .trace-side, .trace-plate, .operator-side, .operator-evidence, .phone-side, .phone-stage, .metrics-head, .metric-grid, .closing-grid");
    for (const target of revealTargets) {
      target.classList.add("reveal");
      if (target.matches(".surfaces-stage, .phone-stage")) target.classList.add("from-left");
      if (target.matches(".operator-evidence, .trace-plate")) target.classList.add("from-right");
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

  /* Hero cards: hovering or focusing a card draws it out of the stack.
     The card is a real link, so a click (or a tap) jumps to its chapter. */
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

  /* Context projection */
  const projectionCard = $("#projection-card");
  const projectionToggle = $("#projection-toggle");
  const tokenCount = $("#token-count");
  const omitCount = $("#omit-count");
  const windowBar = $("#window-bar");
  const projectionCopy = $("#projection-copy");
  const projectionFootCopy = $("#projection-foot-copy");

  function setProjection(enabled) {
    if (!projectionCard || !projectionToggle) return;
    projectionCard.classList.toggle("is-projected", enabled);
    projectionToggle.setAttribute("aria-checked", String(enabled));
    if (tokenCount) tokenCount.textContent = enabled ? "15.9K" : "212K";
    if (omitCount) omitCount.textContent = enabled ? "92.5%" : "0%";
    if (windowBar) windowBar.style.width = enabled ? "7.5%" : "100%";
    if (projectionCopy) {
      projectionCopy.textContent = enabled
        ? "只保留用户指令、计划与最近尾部；旧工具输出不再占用窗口。"
        : "完整历史：所有工具调用与旧消息都在窗口里。";
    }
    if (projectionFootCopy) {
      projectionFootCopy.textContent = enabled
        ? "已折叠 3 条旧过程；历史仍可通过 session://current/history 回读。"
        : "切到投影后，只折叠视图，不改写历史。";
    }
  }

  projectionToggle?.addEventListener("click", () => {
    setProjection(projectionToggle.getAttribute("aria-checked") !== "true");
  });

  /* Sticky stages: the window (01) and the phone (03) are sticky; steps drive the strip by click or by scroll */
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
        // Ignore the steps the smooth scroll passes through, so the stage does not flicker.
        scrolling = true;
        clearTimeout(scrollTimer);
        scrollTimer = setTimeout(() => { scrolling = false; sync(); }, 1200);
        steps[next].scrollIntoView({ behavior: reduceMotion ? "auto" : "smooth", block: "center" });
      }
    }

    /* On wide screens the scroll drives the stage: the active step is the last one whose top passed the reading line. */
    function sync() {
      stageTicking = false;
      if (!wide.matches || scrolling) return;
      const line = window.innerHeight * 0.45;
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
      { label: "02 · 浏览器跟进", note: "真实工作台 · mink-server" },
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
})();
