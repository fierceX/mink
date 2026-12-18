// Serve docs/ first, then run:
//   python3 -m http.server 8766 --directory docs
//   node scripts/test-home.mjs
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { mkdirSync } from "node:fs";
const require = createRequire(new URL("../apps/web/package.json", import.meta.url));
const { chromium } = require("@playwright/test");
const base = process.env.MINK_HOME_URL || "http://127.0.0.1:8766/index.html";
const output = new URL("../target/home-browser/", import.meta.url);
mkdirSync(output, { recursive: true });

// Real screenshots that must be shown whole, at a size set by the page.
const REAL_SHOTS = {
  heroCli: ".hero-card-cli img[src='assets/cli/tui-full.png']",
  heroWeb: ".hero-card-web img[src='assets/web/session-full.png']",
  heroPhone: ".hero-card-phone img[src='assets/hmos/code.jpg']",
  cli: "#surfaces img[src='assets/cli/tui-full.png']",
  web: "#surfaces img[src='assets/web/session-full.png']",
  phone: "#phone img[src='assets/hmos/code.jpg']",
  trace: "#trace img[src='assets/trace/report.png']",
  topology: "#operator img[src='assets/topology/report.png']",
  peerPairing: "#peers img[src='assets/peers/pairing.png']",
  peerDevices: "#peers img[src='assets/peers/devices.png']",
  peerSwitcher: "#peers img[src='assets/peers/switcher-mobile.png']",
};
// Copy and affordances the redesign removed on purpose: no stale wording, no fake links, no click-to-enlarge.
const REMOVED_COPY = ["看真机交付", "宿主决定边界", "平台保留", "已去敏", "匿名化", "已遮蔽", "四种用法", "真机", "点击查看大图", "点击查看完整报告", "查看大图", "构建与启动"];

const visibleImages = (page) => page.locator("img").evaluateAll((nodes) => nodes
  .filter((image) => !image.closest("[hidden]") && image.getBoundingClientRect().width > 0)
  .map((image) => {
    const box = image.getBoundingClientRect();
    return {
      src: image.getAttribute("src"),
      naturalWidth: image.naturalWidth,
      naturalHeight: image.naturalHeight,
      // Layout size: the hero cards are rotated, and a rotated bounding box is not the image's own ratio.
      width: image.offsetWidth,
      height: image.offsetHeight,
      visible: box.width > 0 && box.height > 0,
    };
  }));

function assertWholeImages(images, width) {
  for (const image of images) {
    assert.ok(image.naturalWidth > 0 && image.naturalHeight > 0, `${width}: image not loaded: ${image.src}`);
    const rendered = image.width / image.height;
    const natural = image.naturalWidth / image.naturalHeight;
    assert.ok(Math.abs(rendered - natural) < 0.01, `${width}: image cropped or stretched: ${image.src} (${rendered.toFixed(3)} vs ${natural.toFixed(3)})`);
  }
}

const browser = await chromium.launch({ headless: true });
const errors = [];
for (const width of [320, 390, 768, 1024, 1440]) {
  const page = await browser.newPage({ viewport: { width, height: 900 } });
  page.on("pageerror", (error) => errors.push(`${width}: ${error.message}`));
  await page.goto(base, { waitUntil: "networkidle" });
  // Elements waiting to slide in must not widen the page before the reader scrolls.
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, `${width}: horizontal overflow on load`);
  await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
  await page.waitForTimeout(500);
  await page.evaluate(() => window.scrollTo(0, 0));
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, `${width}: horizontal overflow`);

  // Hero: three real screens, each a real link into its chapter, inside the hero.
  const heroCards = await page.locator(".hero-card").evaluateAll((nodes) => nodes.map((node) => {
    const box = node.getBoundingClientRect();
    return { href: node.getAttribute("href"), left: box.left, right: box.right, bottom: box.bottom, width: box.width, height: box.height };
  }));
  assert.deepEqual(heroCards.map((card) => card.href), ["#surfaces", "#surfaces", "#phone"], `${width}: hero card links`);
  const heroBottom = await page.locator("#top").evaluate((node) => node.getBoundingClientRect().bottom);
  for (const card of heroCards) {
    assert.ok(card.left >= 0 && card.right <= width + 1, `${width}: hero card clipped`);
    assert.ok(card.width > 0 && card.height > 0, `${width}: hero card collapsed`);
    assert.ok(card.bottom <= heroBottom, `${width}: hero card must stay inside the hero`);
  }
  for (const key of ["heroCli", "heroWeb", "heroPhone"]) {
    assert.equal(await page.locator(REAL_SHOTS[key]).count(), 1, `${width}: ${key} must show its real screenshot`);
  }
  // A cascade: the back card is the largest, the front card is smaller and stays inside the stage,
  // and the back card shows a real band above the front one instead of being hidden behind it.
  const heroSizes = await page.evaluate(() => {
    const stage = document.querySelector(".hero-stage").getBoundingClientRect();
    const web = document.querySelector(".hero-card-web").getBoundingClientRect();
    const cli = document.querySelector(".hero-card-cli").getBoundingClientRect();
    return { stage: stage.width, web: web.width, cli: cli.width, band: cli.top - web.top };
  });
  assert.ok(heroSizes.web > heroSizes.cli, `${width}: the back card must be larger than the front card (${Math.round(heroSizes.web)} vs ${Math.round(heroSizes.cli)})`);
  assert.ok(heroSizes.cli <= heroSizes.stage + 1, `${width}: the front card must stay inside the stage`);
  assert.ok(heroSizes.band >= 80, `${width}: the back card must show a real band (${Math.round(heroSizes.band)}px)`);
  assertWholeImages(await visibleImages(page), width);
  // Screenshots are evidence, not links: nothing opens a raw image.
  assert.equal(await page.locator("a[href$='.png'], a[href$='.jpg']").count(), 0, `${width}: screenshots must not be links`);

  if (width === 1440) {
    // Hovering a card draws it out of the stack; leaving the stack puts it back.
    // The Web card is behind the CLI card at rest, so the pointer goes to its visible band.
    await page.locator(".hero-card-web").hover({ position: { x: 60, y: 30 } });
    await page.waitForTimeout(350);
    assert.equal(await page.locator(".hero-card.is-drawn").count(), 1, `${width}: hovering must draw exactly one card`);
    assert.equal(await page.locator(".hero-card-web.is-drawn").count(), 1, `${width}: the hovered card must be the drawn one`);
    const drawn = await page.locator(".hero-card-web").evaluate((node) => {
      const box = node.getBoundingClientRect();
      const cli = document.querySelector(".hero-card-cli").getBoundingClientRect();
      return { left: box.left, top: box.top, right: box.right, bottom: box.bottom, cliTop: cli.top };
    });
    assert.ok(drawn.top < drawn.cliTop && drawn.left >= 0 && drawn.right <= width + 1, `${width}: the drawn card must be fully visible`);
    await page.mouse.move(4, 4);
    await page.waitForTimeout(350);
    assert.equal(await page.locator(".hero-card.is-drawn").count(), 0, `${width}: leaving the stack must put the card back`);
  }

  // 01: the window is a sticky stage; the second step slides it to the Web shot.
  await page.locator(".surfaces-step[data-surface='1']").click();
  await page.waitForTimeout(1100);
  const surfaceSlide = await page.evaluate(() => {
    const viewport = document.querySelector(".surfaces-viewport").getBoundingClientRect();
    const figure = document.querySelector("[data-surface-figure='1']").getBoundingClientRect();
    return {
      offset: Math.abs(figure.left - viewport.left),
      active: document.querySelector(".surfaces-step.is-active")?.dataset.surface,
      label: document.querySelector("#surfaces-label").textContent,
      note: document.querySelector("#surfaces-note").textContent,
      position: getComputedStyle(document.querySelector(".surfaces-stage")).position,
    };
  });
  assert.ok(surfaceSlide.offset < 2, `${width}: window strip did not slide to step 2 (offset ${surfaceSlide.offset.toFixed(1)})`);
  assert.equal(surfaceSlide.active, "1", `${width}: clicked step is not active`);
  assert.equal(surfaceSlide.label, "02 · 浏览器接手", `${width}: stage label did not follow`);
  assert.equal(surfaceSlide.note, "真实工作台 · mink-server", `${width}: stage note did not follow`);
  assert.equal(surfaceSlide.position, width > 900 ? "sticky" : "static", `${width}: window stage stickiness`);
  for (const key of ["cli", "web"]) {
    assert.equal(await page.locator(REAL_SHOTS[key]).count(), 1, `${width}: ${key} must show its real screenshot`);
  }
  assertWholeImages(await visibleImages(page), width);
  if (width === 1440) {
    // Scrolling drives the stage without a click.
    await page.evaluate(() => window.scrollTo({ top: 0, behavior: "instant" }));
    await page.waitForTimeout(400);
    assert.equal(await page.evaluate(() => document.querySelector(".surfaces-step.is-active")?.dataset.surface), "0", "the first step must be active before the chapter");
    await page.evaluate(() => document.querySelector(".surfaces-step[data-surface='1']").scrollIntoView({ block: "center", behavior: "instant" }));
    await page.waitForTimeout(700);
    assert.equal(await page.evaluate(() => document.querySelector(".surfaces-step.is-active")?.dataset.surface), "1", "scroll must drive the window stage");
    const shellBox = await page.locator(".surfaces-shell").boundingBox();
    assert.ok(shellBox.y >= 60 && shellBox.y + shellBox.height <= 900, `the window must stay fully visible while the second step is active (y ${Math.round(shellBox.y)}, h ${Math.round(shellBox.height)})`);
  }

  // Trace and topology evidence stay inside the viewport.
  for (const selector of ["#trace .trace-plate", "#operator .topology-plate"]) {
    await page.locator(selector).scrollIntoViewIfNeeded();
    await page.waitForTimeout(150);
    const box = await page.locator(selector).boundingBox();
    assert.ok(box && box.width <= width && box.width > 0, `${width}: ${selector} overflow`);
  }
  for (const key of ["trace", "topology"]) {
    assert.equal(await page.locator(REAL_SHOTS[key]).count(), 1, `${width}: ${key} must show its real screenshot`);
  }
  // Peer control stage: three real screenshots in one sticky stage, driven by the steps.
  assert.equal(await page.locator("#peers .peers-figure").count(), 3, `${width}: the peer stage needs three screenshots`);
  for (const key of ["peerPairing", "peerDevices", "peerSwitcher"]) {
    assert.equal(await page.locator(REAL_SHOTS[key]).count(), 1, `${width}: ${key} must show its real screenshot`);
  }
  await page.locator(".peers-step[data-peers='1']").click();
  await page.waitForTimeout(1100);
  const peerSlide = await page.evaluate(() => {
    const viewport = document.querySelector(".peers-viewport").getBoundingClientRect();
    const figure = document.querySelector("[data-peers-figure='1']").getBoundingClientRect();
    return {
      offset: Math.abs(figure.left - viewport.left),
      active: document.querySelector(".peers-step.is-active")?.dataset.peers,
      label: document.querySelector("#peers-label").textContent,
      note: document.querySelector("#peers-note").textContent,
      position: getComputedStyle(document.querySelector(".peers-stage")).position,
    };
  });
  assert.ok(peerSlide.offset < 2, `${width}: peer strip did not slide to step 2 (offset ${peerSlide.offset.toFixed(1)})`);
  assert.equal(peerSlide.active, "1", `${width}: clicked peer step is not active`);
  assert.equal(peerSlide.label, "02 · 已配对设备", `${width}: peer stage label did not follow`);
  assert.equal(peerSlide.note, "真实界面 · 设备互控对话框", `${width}: peer stage note did not follow`);
  assert.equal(peerSlide.position, width > 900 ? "sticky" : "static", `${width}: peer stage stickiness`);
  assertWholeImages(await visibleImages(page), width);
  if (width === 1440) {
    // Scrolling drives the peer stage without a click.
    await page.evaluate(() => window.scrollTo({ top: 0, behavior: "instant" }));
    await page.waitForTimeout(400);
    assert.equal(await page.evaluate(() => document.querySelector(".peers-step.is-active")?.dataset.peers), "0", "the first peer step must be active before the chapter");
    await page.evaluate(() => document.querySelector(".peers-step[data-peers='2']").scrollIntoView({ block: "center", behavior: "instant" }));
    await page.waitForTimeout(700);
    assert.equal(await page.evaluate(() => document.querySelector(".peers-step.is-active")?.dataset.peers), "2", "scroll must drive the peer stage");
  }
  await page.locator(".peers-step[data-peers='0']").click();
  await page.waitForTimeout(1100);
  assert.equal(await page.locator("img[src$='-preview.png']").count(), 0, `${width}: pre-scaled preview assets must not be referenced`);
  assert.equal(await page.locator(".phone-cta").count(), 0, `${width}: the standalone phone card must be gone`);

  // Phone stage: the strip slides, and on wide screens the stage sticks while the steps scroll.
  await page.locator(".phone-step[data-phone='2']").click();
  await page.waitForTimeout(1100);
  const slide = await page.evaluate(() => {
    const frame = document.querySelector(".phone-frame").getBoundingClientRect();
    const figure = document.querySelector("[data-phone-figure='2']").getBoundingClientRect();
    const active = document.querySelector(".phone-step.is-active")?.dataset.phone;
    return { offset: Math.abs(figure.left - (frame.left + 9)), active, position: getComputedStyle(document.querySelector(".phone-stage")).position };
  });
  assert.ok(slide.offset < 2, `${width}: phone strip did not slide to step 3 (offset ${slide.offset.toFixed(1)})`);
  assert.equal(slide.active, "2", `${width}: clicked step is not active`);
  assert.equal(slide.position, width > 900 ? "sticky" : "static", `${width}: phone stage stickiness`);
  if (width === 1440) {
    // Scrolling a later step into the middle band drives the stage without a click.
    await page.evaluate(() => document.querySelector(".phone-step[data-phone='4']").scrollIntoView({ block: "center", behavior: "instant" }));
    await page.waitForTimeout(700);
    assert.equal(await page.evaluate(() => document.querySelector(".phone-step.is-active")?.dataset.phone), "4", "scroll must drive the phone stage");
    const frameBox = await page.locator(".phone-frame").boundingBox();
    assert.ok(frameBox.y >= 60 && frameBox.y + frameBox.height <= 900, `the device must stay fully visible while the last step is active (y ${Math.round(frameBox.y)})`);
    await page.evaluate(() => window.scrollTo({ top: document.body.scrollHeight, behavior: "instant" }));
    await page.waitForTimeout(500);
    assert.equal(await page.evaluate(() => document.querySelector(".phone-step.is-active")?.dataset.phone), "4", "the last step must stay active at the page end");
  }

  if (width === 1440 || width === 390) {
    // Clip in page coordinates at scroll top, so the sticky header never overlaps a section in the evidence shots.
    const clipShot = async (selector, file) => {
      await page.evaluate(() => window.scrollTo({ top: 0, left: 0, behavior: "instant" }));
      await page.waitForTimeout(120);
      const box = await page.locator(selector).boundingBox();
      await page.screenshot({ path: new URL(file, output).pathname, fullPage: true, clip: box });
    };
    await page.mouse.move(4, 4);
    await page.waitForTimeout(300);
    await page.evaluate(() => window.scrollTo(0, 0));
    await page.waitForTimeout(200);
    await page.screenshot({ path: new URL(`${width}-hero.png`, output).pathname });
    if (width === 1440) {
      for (const name of ["cli", "web", "phone"]) {
        await page.locator(`.hero-card-${name}`).hover(name === "web" ? { position: { x: 60, y: 30 } } : undefined);
        await page.waitForTimeout(350);
        await clipShot("#top", `${width}-hero-${name}.png`);
      }
      await page.mouse.move(4, 4);
      await page.waitForTimeout(350);
    }
    await page.locator(".surfaces-step[data-surface='0']").click();
    await page.waitForTimeout(1100);
    await clipShot("#surfaces", `${width}-surfaces-cli.png`);
    await page.locator(".surfaces-step[data-surface='1']").click();
    await page.waitForTimeout(1100);
    // The stage follows the scroll, so the Web state is captured where the reader sees it.
    await page.screenshot({ path: new URL(`${width}-surfaces-web.png`, output).pathname });
    await page.locator(".surfaces-step[data-surface='0']").click();
    await page.waitForTimeout(1100);
    for (const [selector, file] of [["#operator", "operator"], ["#phone", "phone"], ["#peers", "peers"], ["#context", "context"], ["#trace", "trace"], [".metrics", "metrics"], ["#start", "start"]]) {
      await page.waitForTimeout(200);
      await clipShot(selector, `${width}-${file}.png`);
    }
  }

  if (width === 1440) {
    const structure = await page.evaluate(() => ({
      sections: [...document.querySelectorAll("main > section[id]")].map((section) => section.id),
      navTargets: [...document.querySelectorAll(".nav-links a[data-nav]")].map((link) => link.getAttribute("href")),
      metrics: document.querySelectorAll(".metrics .metric").length,
      metricGroups: document.querySelectorAll(".metrics .metric-group").length,
      inlineLinks: [...document.querySelectorAll("main .text-link")].map((link) => ({ text: link.textContent.trim(), external: link.target === "_blank" })),
      externalLinks: [...document.querySelectorAll('a[target="_blank"]')].map((link) => link.textContent.trim()),
      startSteps: document.querySelectorAll("#start .start-panel:not([hidden]) .start-steps li").length,
      startTabs: document.querySelectorAll("#start .start-tab").length,
      startLinks: [...document.querySelectorAll('a[href="#start"]')].length,
      oldStartLinks: document.querySelectorAll('a[href="index.html#start"]').length,
      docLinks: [...document.querySelectorAll('a[href^="#docs/"]')].map((link) => link.getAttribute("href")),
      oldDocLinks: document.querySelectorAll('a[href^="index.html#docs/"]').length,
      embedModes: document.querySelectorAll(".embed-modes li").length,
      surfacesSteps: document.querySelectorAll(".surfaces-step").length,
      heroCards: document.querySelectorAll(".hero-card").length,
      heights: Object.fromEntries([...document.querySelectorAll("main > section")].map((section) => [section.id || section.className.split(" ")[0], Math.round(section.getBoundingClientRect().height)])),
      html: document.documentElement.outerHTML,
    }));
    console.log("section heights @1440:", JSON.stringify(structure.heights));
    assert.deepEqual(structure.sections, ["top", "surfaces", "peers", "phone", "operator", "context", "trace", "start"], "section order");
    assert.deepEqual(structure.navTargets, ["#surfaces", "#peers", "#phone", "#operator", "#context", "#trace"], "nav targets");
    assert.equal(structure.metrics, 8, "metrics section needs eight measured numbers");
    assert.equal(structure.metricGroups, 3, "metrics section needs three groups");
    // Inline links share one style: internal links end in →, external links in ↗.
    assert.ok(structure.inlineLinks.length >= 5, "inline links must stay on the page");
    for (const link of structure.inlineLinks) {
      const arrow = link.text.slice(-1);
      assert.equal(arrow, link.external ? "↗" : "→", `inline link arrow does not match its target: ${link.text}`);
    }
    // Every link that leaves the site says so, in the nav and footer too.
    for (const text of structure.externalLinks) {
      assert.ok(text.endsWith("↗"), `external link must end in ↗: ${text}`);
    }
    // Quick start lives on this page: every start link lands on it, none on the old page.
    assert.equal(structure.startTabs, 2, "quick start needs CLI and Rust embed tabs");
    assert.equal(structure.startSteps, 3, "quick start needs three steps");
    assert.ok(structure.startLinks >= 2, "nav and hero must link to the quick start");
    assert.equal(structure.oldStartLinks, 0, "no link may point at the old page's start section");
    // Documentation links all go through the docs reader.
    assert.equal(structure.docLinks.length, 10, "ten documentation links");
    for (const href of structure.docLinks) {
      assert.match(href, /^#docs\/(CHANGELOG|start\/overview|start\/quickstart|integration\/rust|integration\/python|concepts\/context|guides\/observability|surfaces\/peers)\.md$/, `unexpected doc link: ${href}`);
    }
    assert.equal(structure.oldDocLinks, 0, "no documentation link may point at the old page");
    assert.equal(structure.embedModes, 3, "embed chapter needs the three integration modes");
    assert.equal(structure.surfacesSteps, 2, "01 needs the two steps");
    assert.equal(structure.heroCards, 3, "hero needs three cards");
    for (const phrase of REMOVED_COPY) {
      assert.ok(!structure.html.includes(phrase), `removed copy still present: ${phrase}`);
    }
    // Chapters alternate: evidence left / text right, then text left / evidence right.
    const sides = await page.evaluate(() => {
      const left = (selector) => document.querySelector(selector).getBoundingClientRect().left;
      return {
        surfacesStage: left("#surfaces .surfaces-stage"), surfacesSide: left("#surfaces .surfaces-side"),
        operatorText: left("#operator .operator-side"), operatorEvidence: left("#operator .operator-evidence"),
        phoneStage: left("#phone .phone-stage"), phoneSteps: left("#phone .phone-steps"),
        peersSide: left("#peers .peers-side"), peersStage: left("#peers .peers-stage"),
        traceText: left("#trace .trace-side"), tracePlate: left("#trace .trace-plate"),
      };
    });
    assert.ok(sides.surfacesStage < sides.surfacesSide, "01: window left, steps right");
    assert.ok(sides.operatorText < sides.operatorEvidence, "02: text left, evidence right");
    assert.ok(sides.phoneStage < sides.phoneSteps, "03: device left, steps right");
    assert.ok(sides.peersSide < sides.peersStage, "04: steps left, stage right");
    assert.ok(sides.traceText < sides.tracePlate, "06: text left, evidence right");
  }

  // Documentation opens on this page: a link loads the document into the reader, and back closes it.
  await page.locator(".nav-links a[href='#docs/start/overview.md']").click();
  await page.locator("#docs-view").waitFor({ state: "visible" });
  await page.waitForFunction(() => document.querySelector("#docs-content h1")?.textContent.trim().length > 0);
  const docState = await page.evaluate(() => ({
    pathname: location.pathname,
    hash: location.hash,
    title: document.getElementById("docs-title").textContent,
    heading: document.querySelector("#docs-content h1").textContent.replace(/^\s*#\s*/, "").trim(),
    source: document.getElementById("docs-source").getAttribute("href"),
    pager: document.querySelectorAll("#docs-pager a").length,
    locked: document.body.classList.contains("docs-open"),
    progressHidden: getComputedStyle(document.querySelector(".scroll-progress")).display === "none",
    paragraphs: document.querySelectorAll("#docs-content p").length,
  }));
  assert.ok(docState.pathname.endsWith("/index.html"), `${width}: the reader must stay on this page`);
  assert.equal(docState.hash, "#docs/start/overview.md", `${width}: reader hash`);
  assert.equal(docState.heading, "文档总览", `${width}: reader heading`);
  assert.equal(docState.title, docState.heading, `${width}: reader title must follow the document`);
  assert.ok(docState.source.endsWith("/docs/start/overview.md"), `${width}: reader source link`);
  assert.ok(docState.pager >= 1, `${width}: reader pager`);
  assert.equal(docState.locked, true, `${width}: the page behind the reader must not scroll`);
  assert.equal(docState.progressHidden, true, `${width}: the page's reading progress bar must not show over the reader`);
  assert.ok(docState.paragraphs >= 5, `${width}: the document body must render`);
  if (width === 1440) await page.screenshot({ path: new URL("1440-docs-overview.png", output).pathname });
  // A document link inside the reader stays in the reader.
  const inner = page.locator("#docs-content a[href^='#docs/']").first();
  const innerHref = await inner.getAttribute("href");
  await inner.click();
  await page.waitForFunction((href) => location.hash === href, innerHref);
  await page.waitForFunction(() => document.querySelector("#docs-content h1")?.textContent.trim().length > 0);
  assert.equal(await page.locator("#docs-view").isVisible(), true, `${width}: a document link must stay in the reader`);
  await page.locator("#docs-back").click();
  assert.equal(await page.locator("#docs-view").isVisible(), false, `${width}: back must close the reader`);
  assert.equal(await page.evaluate(() => location.hash), "", `${width}: back must clear the docs hash`);
  assert.equal(await page.evaluate(() => document.body.classList.contains("docs-open")), false, `${width}: back must unlock the page`);

  if (width === 1440) {
    // A deep link opens the requested document directly.
    const deepPage = await browser.newPage({ viewport: { width, height: 900 } });
    deepPage.on("pageerror", (error) => errors.push(`${width}: ${error.message}`));
    await deepPage.goto(`${base}#docs/guides/observability.md`, { waitUntil: "networkidle" });
    await deepPage.locator("#docs-view").waitFor({ state: "visible" });
    await deepPage.waitForFunction(() => document.querySelector("#docs-content h1")?.textContent.trim().length > 0);
    const deep = await deepPage.evaluate(() => ({
      title: document.getElementById("docs-title").textContent,
      source: document.getElementById("docs-source").getAttribute("href"),
    }));
    assert.ok(deep.source.endsWith("/docs/guides/observability.md"), "a deep link must load the requested document");
    assert.notEqual(deep.title, "文档", "a deep link must show the document title");
    await deepPage.screenshot({ path: new URL("1440-docs-reader.png", output).pathname });
    await deepPage.keyboard.press("Escape");
    assert.equal(await deepPage.locator("#docs-view").isVisible(), false, "Escape must close the reader");
    await deepPage.close();
  }

  // Reader capabilities carried over from the old page: sidebar tree, table of contents,
  // heading anchors, code copy and the narrow-screen drawer.
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.goto(`${base}#docs/reference/configuration.md`);
  await page.locator("#docs-view").waitFor({ state: "visible" });
  await page.waitForFunction(() => document.querySelector("#docs-content h1")?.textContent.trim().length > 0);
  const tree = await page.evaluate(async () => ({
    links: document.querySelectorAll("#doc-navigation a[data-path]").length,
    groups: document.querySelectorAll("#doc-navigation details.doc-tree").length,
    active: document.querySelector("#doc-navigation a.active")?.dataset.path || null,
    current: document.querySelector('#doc-navigation a[aria-current="page"]')?.dataset.path || null,
    manifest: (await (await fetch("manifest.json")).json()).length,
  }));
  assert.equal(tree.links, tree.manifest, `${width}: the sidebar must list every manifest entry`);
  assert.ok(tree.groups >= 2, `${width}: the sidebar must group documents`);
  assert.equal(tree.active, "reference/configuration.md", `${width}: the sidebar must highlight the open document`);
  assert.equal(tree.current, "reference/configuration.md", `${width}: the sidebar must mark the open document as current`);
  // Code blocks carry a language label and a copy button that writes the code to the clipboard.
  const expectedCode = await page.locator("#docs-content .code-frame code").first().textContent();
  await page.locator("#docs-content .code-copy").first().click();
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), expectedCode, `${width}: copy must write the code`);
  assert.equal(await page.locator("#copy-toast").isVisible(), true, `${width}: copy must confirm`);
  // Heading anchors update the address without leaving the reader.
  await page.locator("#docs-content h1").hover();
  const anchorHref = await page.locator("#docs-content .heading-anchor").first().getAttribute("href");
  await page.locator("#docs-content .heading-anchor").first().click();
  await page.waitForFunction((href) => location.hash.endsWith(href), anchorHref);
  // The drawer is the only way to reach the sidebar on narrow screens.
  if (width <= 820) {
    await page.locator("#doc-nav-toggle").click();
    await page.locator("#doc-nav-backdrop").waitFor({ state: "visible" });
    await page.getByRole("button", { name: "关闭导航", exact: true }).waitFor({ state: "visible" });
    assert.equal(await page.evaluate(() => document.activeElement.classList.contains("doc-nav-close")), true, `${width}: opening the drawer must move focus into it`);
    await page.keyboard.press("Shift+Tab");
    assert.ok(await page.evaluate(() => document.getElementById("doc-sidebar").contains(document.activeElement)), `${width}: Tab must stay inside the drawer`);
    await page.keyboard.press("Escape");
    assert.equal(await page.locator("#doc-sidebar").isVisible(), false, `${width}: Escape must close the drawer`);
    assert.equal(await page.evaluate(() => document.activeElement.id), "doc-nav-toggle", `${width}: Escape must return focus to the toggle`);
    assert.equal(await page.locator("#docs-view").isVisible(), true, `${width}: Escape in the drawer must not close the reader`);
    await page.locator("#doc-nav-toggle").click();
    await page.locator("#doc-sidebar").waitFor({ state: "visible" });
  }
  // Only the open document's group is expanded; other groups open on demand.
  await page.locator("#doc-navigation summary.group").filter({ hasText: /^入门$/ }).click();
  await page.locator('#doc-navigation a[data-path="start/quickstart.md"]').click();
  await page.waitForFunction(() => location.hash === "#docs/start/quickstart.md");
  await page.waitForFunction(() => document.querySelector("#docs-content h1")?.textContent.replace(/^\s*#\s*/, "").trim() === "快速开始");
  if (width <= 820) assert.equal(await page.locator("#doc-sidebar").isVisible(), false, `${width}: choosing a document must close the drawer`);
  // The table of contents mirrors h2/h3 and jumps to the heading (checked on a long document).
  await page.goto(`${base}#docs/reference/configuration.md`);
  // Wait for the document itself, not for a section title: the first heading of this page changes as the document grows.
  await page.waitForFunction(() => document.querySelector("#docs-content h1")?.textContent.replace(/^\s*#\s*/, "").trim() === "配置参考");
  await page.waitForFunction(() => document.querySelectorAll("#doc-toc-list a").length > 0);
  const toc = await page.evaluate(() => ({
    entries: [...document.querySelectorAll("#doc-toc-list a")].map((link) => link.textContent),
    headings: [...document.querySelectorAll("#docs-content h2, #docs-content h3")].map((heading) => heading.textContent.replace(/^\s*#\s*/, "").trim()),
    hasToc: document.getElementById("doc-toc-panel").classList.contains("has-toc"),
  }));
  assert.equal(toc.hasToc, true, `${width}: a document with headings must get a table of contents`);
  assert.deepEqual(toc.entries, toc.headings, `${width}: the table of contents must mirror h2/h3`);
  if (width <= 1240) {
    await page.locator("#doc-toc-toggle").click();
    await page.locator("#doc-toc-panel").waitFor({ state: "visible" });
    const panelHeight = await page.locator("#doc-toc-panel").evaluate((panel) => panel.getBoundingClientRect().height);
    assert.ok(panelHeight <= 900 * 0.45, `${width}: the toggled table of contents must stay bounded (${Math.round(panelHeight)}px)`);
  }
  const tocHref = await page.locator("#doc-toc-list a").nth(3).getAttribute("href");
  await page.locator("#doc-toc-list a").nth(3).click();
  await page.waitForFunction((href) => location.hash.endsWith(href), tocHref);
  await page.waitForFunction((href) => {
    const view = document.getElementById("docs-view");
    const top = document.getElementById(decodeURIComponent(href.slice(1))).getBoundingClientRect().top;
    return top <= view.querySelector(".docs-topbar").offsetHeight + 24;
  }, tocHref);
  // A wide table or code block scrolls inside the reader instead of widening it.
  assert.equal(await page.evaluate(() => { const view = document.getElementById("docs-view"); return view.scrollWidth > view.clientWidth; }), false, `${width}: reader overflow`);
  // Anchored document links survive reload and history navigation.
  await page.goto(`${base}#docs/guides/collaboration.md`);
  await page.locator("#docs-content h1").waitFor();
  const anchored = page.locator('#docs-content a[href^="#docs/reference/configuration.md#"]').first();
  assert.equal(await anchored.evaluate((link) => decodeURIComponent(link.getAttribute("href").split("#").pop())), "多模态图片输入", `${width}: the anchored link must keep its heading`);
  await anchored.click();
  await page.waitForURL("**#docs/reference/configuration.md#*");
  await page.reload();
  await page.locator("#多模态图片输入").waitFor();
  await page.goBack();
  await page.locator("#docs-content h1").waitFor();
  assert.equal(await page.evaluate(() => location.hash), "#docs/guides/collaboration.md", `${width}: back must return to the previous document`);
  await page.goForward();
  await page.locator("#多模态图片输入").waitFor();
  if (width === 1440) {
    // Old links keep working: the replay anchor opens the collaboration guide, old chapter anchors map to current sections.
    await page.goto(`${base}#replay`);
    await page.waitForFunction(() => location.hash === "#docs/guides/collaboration.md");
    await page.locator("#docs-content h1").waitFor();
    await page.goto(`${base}#usages`);
    await page.waitForFunction(() => location.hash === "#surfaces");
    assert.equal(await page.locator("#docs-view").isVisible(), false, "an old chapter anchor must not open the reader");
    await page.waitForFunction(() => { const box = document.getElementById("surfaces").getBoundingClientRect(); return box.top < innerHeight && box.bottom > 0; }, null, { timeout: 5000 });
  }
  await page.close();
}
await browser.close();
assert.deepEqual(errors, [], "page errors");
console.log("home browser checks passed");
