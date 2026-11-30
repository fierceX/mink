// Serve target/docs-site at MINK_DOCS_URL (default http://127.0.0.1:8026/).
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { mkdirSync } from 'node:fs';
const require = createRequire(new URL('../apps/web/package.json', import.meta.url));
const { chromium } = require('@playwright/test');
const browser = await chromium.launch({headless:true});
const base = process.env.MINK_DOCS_URL || 'http://127.0.0.1:8026/';
mkdirSync('target/docs-browser', {recursive:true});
for (let attempt=0; attempt<20; attempt++) {
  try { const response=await fetch(base); if(response.ok) break; } catch (_) { /* server starting */ }
  if(attempt===19) throw new Error(`Preview unavailable: ${base}`);
  await new Promise(resolve=>setTimeout(resolve,100));
}
try {
  for (const width of [320,390,768,1024,1440]) {
    const page = await browser.newPage({viewport:{width,height:900},reducedMotion:'reduce'});
    await page.context().grantPermissions(['clipboard-read','clipboard-write']);
    const errors=[]; page.on('pageerror', error=>errors.push(error.message));
    await page.goto(base);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, `${width}: homepage overflow`);
    assert.equal(await page.locator('#hero-title span').first().evaluate(el => getComputedStyle(el).animationName), 'none');
    await page.locator('#usages .visual-index a[aria-current]').waitFor();
    assert.equal(await page.locator('.hero-terminal').count(), 0);
    await page.screenshot({path:`target/docs-browser/${width}-home.png`});
    if (width === 1440 || width === 390) {
      await page.emulateMedia({reducedMotion:'no-preference'});
      await page.reload();
      assert.match(await page.locator('#hero-title span').first().evaluate(el => getComputedStyle(el).animationName), /title-arrival/);
      for (const [section, anchor, active, artifact] of [
        ['usages', 'entry-web', '1', 'entry'],
        ['features', 'context', '1', 'context'],
        ['hmos', 'phone-files', '2', 'phone'],
      ]) {
        await page.locator(`#${section} .visual-index a[href="#${anchor}"]`).click();
        await page.waitForURL(`**#${anchor}`);
        await page.locator(`#${section} [data-story][data-active="${active}"]`).waitFor();
        if (section !== 'hmos') {
          assert.equal(await page.locator(`#${section} .open-visual`).evaluate(el => getComputedStyle(el).borderWidth), '0px');
        }
        if (section === 'usages') {
          await page.waitForFunction(() => getComputedStyle(document.querySelector('[data-shell="1"]')).opacity === '1');
          assert.equal(await page.locator('.entry-core').count(), 0);
          const webWidth = await page.locator('.entry-web').evaluate(el => el.offsetWidth);
          for (const [anchor, shell] of [['entry-cli', '0'], ['entry-sdk', '2'], ['entry-phone', '3']]) {
            await page.locator(`#usages .visual-index a[href="#${anchor}"]`).click();
            await page.waitForFunction(index => {
              const visible = [...document.querySelectorAll('.entry-shell')].filter(el => getComputedStyle(el).visibility === 'visible');
              return visible.length === 1 && visible[0].dataset.shell === index;
            }, shell);
            if (shell === '2') {
              await page.locator('.sdk-module').getByText('Mink SDK').waitFor();
              assert.equal(await page.locator('.entry-sdk code').count(), 0);
              await page.screenshot({path:`target/docs-browser/${width}-stage-sdk.png`, animations:'disabled'});
            }
            if (shell === '3') {
              const appWidth = await page.locator('.entry-phone').evaluate(el => el.offsetWidth);
              assert.equal(appWidth, webWidth, 'App and Web use the same composition width');
              const workspace = page.locator('.shell-workspace');
              await workspace.waitFor();
              assert.equal((await workspace.textContent()).trim(), '');
              assert.doesNotMatch(await page.locator('.entry-phone').textContent(), /DOCX|分析报告|生成文档/);
              await page.screenshot({path:`target/docs-browser/${width}-stage-app.png`, animations:'disabled'});
            }
          }
          await page.locator('#usages .visual-index a[href="#entry-web"]').click();
          await page.waitForFunction(() => getComputedStyle(document.querySelector('[data-shell="1"]')).opacity === '1');
        }
        if (section === 'hmos') {
          const fit = await page.locator('.phone-art [data-view="2"] img').evaluate(async image => {
            await image.decode();
            const frame = image.closest('.phone-art');
            return [image.offsetWidth / frame.clientWidth, image.offsetWidth / image.offsetHeight, image.naturalWidth / image.naturalHeight];
          });
          assert.ok(fit[0] > .99, 'the screenshot occupies the width of the frame');
          assert.ok(Math.abs(fit[1] - fit[2]) < .006, 'the screenshot preserves source proportions');
        }
        await page.screenshot({path:`target/docs-browser/${width}-stage-${artifact}.png`, animations:'disabled'});
      }
      await page.emulateMedia({reducedMotion:'reduce'});
    }
    await page.locator('.usage-web').click();
    await page.waitForURL('**#start');
    await page.locator('#tab-server.active').waitFor();
    for (const path of ['start/overview.md','reference/configuration.md']) {
      await page.goto(`${base}#docs/${path}`);
      await page.locator('.doc-content h1').waitFor();
      assert.equal(await page.locator('.doc-pager').count(),1);
      const overflow = await page.evaluate(()=>document.documentElement.scrollWidth>innerWidth);
      assert.equal(overflow,false,`${width} ${path}: page overflow`);
      if (path === 'reference/configuration.md') {
        const expected = await page.locator('.code-frame code').first().textContent();
        await page.locator('.code-copy').first().click();
        assert.equal(await page.evaluate(()=>navigator.clipboard.readText()), expected);
        await page.evaluate(()=>scrollTo(0,0));
      }
      await page.screenshot({path:`target/docs-browser/${width}-${path.split('/')[1]}.png`});
      if (width<=820) {
        await page.getByRole('button',{name:'文档导航',exact:true}).click();
        await page.getByRole('button',{name:'关闭导航'}).waitFor({state:'visible'});
        await page.keyboard.press('Shift+Tab');
        assert.ok(await page.evaluate(()=>document.getElementById('doc-sidebar').contains(document.activeElement)));
        await page.keyboard.press('Escape');
        assert.equal(await page.evaluate(()=>document.activeElement.id),'doc-nav-toggle');
      }
      if(width<=1240) {
        await page.getByRole('button',{name:'本文目录',exact:true}).click();
        await page.locator('#doc-toc-panel').waitFor({state:'visible'});
        await page.locator('#doc-toc-list a').first().click();
        assert.ok((await page.url()).includes('#'));
      }
    }
    await page.goto(`${base}#docs/guides/images.md`);
    await page.locator('.doc-content h1').waitFor();
    await page.locator('.doc-content a[href="#docs/reference/configuration.md#%E5%A4%9A%E6%A8%A1%E6%80%81%E5%9B%BE%E7%89%87%E8%BE%93%E5%85%A5"]').first().click();
    await page.waitForURL('**#docs/reference/configuration.md#*');
    await page.reload(); await page.locator('#多模态图片输入').waitFor();
    await page.goBack(); await page.locator('.doc-content h1').waitFor();
    await page.goForward(); await page.locator('#多模态图片输入').waitFor();
    if (width === 1440) {
      await page.goto(`${base}#replay`);
      await page.waitForURL('**#docs/examples/guided-env-parser.md');
      await page.getByRole('heading', {name: /实跑案例：修复/}).waitFor();
    }
    assert.deepEqual(errors,[]);
    console.log(`Browser verification passed: ${width}px homepage/stages/quickstart/navigation/TOC/links/refresh/history/overflow`);
    await page.close();
  }
} finally {await browser.close();}
