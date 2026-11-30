(() => {
  const motion = matchMedia("(prefers-reduced-motion: reduce)");

  const stories = [...document.querySelectorAll("[data-story]")].map(element => ({
    element,
    visual: element.querySelector(".product-visual"),
    beats: [...element.querySelectorAll("[data-beat]")],
    links: [...element.querySelectorAll(".visual-index a")],
    active: -1,
  }));
  let frame = 0;

  function render() {
    frame = 0;
    for (const story of stories) {
      const bounds = story.element.getBoundingClientRect();
      if (!bounds.height || bounds.top > innerHeight || bounds.bottom < 0) continue;

      const docked = innerWidth <= 820;
      const line = docked
        ? parseFloat(getComputedStyle(story.visual).top) + story.visual.offsetHeight + 21
        : Math.min(255, innerHeight * .31);
      const tops = story.beats.map(beat => beat.getBoundingClientRect().top);
      const scene = Math.max(0, tops.findLastIndex(top => top <= line));
      const distance = tops[scene + 1] - tops[scene];
      const fraction = distance > 0 ? Math.max(0, Math.min(1, (line - tops[scene]) / distance)) : 0;
      story.element.style.setProperty("--beat-progress", motion.matches ? "1" : fraction.toFixed(3));

      if (story.active !== scene) {
        story.active = scene;
        story.element.dataset.active = scene;
        story.beats.forEach((beat, i) => beat.classList.toggle("is-current", i === scene));
        story.links.forEach((link, i) => {
          if (i === scene) link.setAttribute("aria-current", "location");
          else link.removeAttribute("aria-current");
        });
      }
    }
  }

  function schedule() {
    if (!frame) frame = requestAnimationFrame(render);
  }

  addEventListener("scroll", schedule, { passive: true });
  addEventListener("resize", schedule, { passive: true });
  motion.addEventListener("change", schedule);
  const observer = new ResizeObserver(schedule);
  stories.forEach(({ element }) => observer.observe(element));
  schedule();
})();
