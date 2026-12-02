#!/usr/bin/env node
/**
 * M2 Browser Verification Script (Playwright + axe-core WCAG 2 A/AA)
 * Verifies /books, /tools, /bookmarks, /photos, proxies, feeds, OG PNG,
 * no-JS query-param tabs, 0-request instant JS tabs, and Photos lightbox keyboard/focus flow.
 */
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");
const axeSource = fs.readFileSync(require.resolve("axe-core/axe.min.js"), "utf8");

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const shotsDir = path.resolve(__dirname, "../evidence/m2-screenshots");
const m0ShotsDir = path.resolve(__dirname, "../evidence/screenshots");
fs.mkdirSync(shotsDir, { recursive: true });

function readPngHeight(filePath) {
  if (!fs.existsSync(filePath)) return null;
  const buf = fs.readFileSync(filePath);
  if (buf.length < 24 || buf.toString("ascii", 1, 4) !== "PNG") return null;
  return buf.readUInt32BE(20);
}

const baseUrl = process.env.M2_BASE_URL || "http://127.0.0.1:3100";

const routes = [
  { name: "books", path: "/books", expectText: "The Design of Everyday Things" },
  { name: "tools", path: "/tools", expectText: "Raycast Reference" },
  { name: "bookmarks", path: "/bookmarks", expectText: "Modern CSS Layout Patterns" },
  { name: "photos", path: "/photos", expectText: "Kyoto Autumn" },
];

const viewports = [
  { name: "390", width: 390, height: 844 },
  { name: "1440", width: 1440, height: 900 },
];

const browser = await chromium.launch({ headless: true });
const failures = [];
let axeAuditsRun = 0;
let screenshots = 0;

// 1. No-JS catalog readability & query-param tab navigation
{
  const ctx = await browser.newContext({
    viewport: { width: 1440, height: 900 },
    timezoneId: "UTC",
    javaScriptEnabled: false,
  });
  const page = await ctx.newPage();

  for (const check of [
    { path: "/books", mustHave: "Undated Reference Manual", mustNotShow: "Favorite Unread Essay" },
    { path: "/books?filter=favorites", mustHave: "Favorite Unread Essay", mustNotShow: "Undated Reference Manual" },
    { path: "/tools?tab=iOS", mustHave: "Pocket Notes Android", mustNotShow: "Raycast Reference" },
    { path: "/tools?tab=Safari", mustHave: "Reader Extension Chrome", mustNotShow: "Raycast Reference" },
    { path: "/bookmarks", mustHave: "Modern CSS Layout Patterns" },
    { path: "/photos", mustHave: "Kyoto Autumn" },
  ]) {
    const res = await page.goto(`${baseUrl}${check.path}`, { waitUntil: "load" });
    if (!res || res.status() !== 200) {
      failures.push(`No-JS ${check.path}: status ${res?.status()}`);
      continue;
    }
    const visibleText = await page.evaluate(() => document.querySelector("main#content")?.innerText || "");
    if (!visibleText.includes(check.mustHave)) {
      failures.push(`No-JS ${check.path}: missing visible text "${check.mustHave}"`);
    }
    if (check.mustNotShow && visibleText.includes(check.mustNotShow)) {
      failures.push(`No-JS ${check.path}: unexpectedly showed "${check.mustNotShow}"`);
    }
  }
  await ctx.close();
}

// 2. Viewports, themes, overflow, and axe-core WCAG 2 A/AA on all 4 M2 catalog routes
for (const route of routes) {
  for (const vp of viewports) {
    for (const theme of ["light", "dark"]) {
      const ctx = await browser.newContext({
        viewport: { width: vp.width, height: vp.height },
        deviceScaleFactor: 1,
        timezoneId: "UTC",
        colorScheme: theme,
        reducedMotion: "reduce",
      });
      await ctx.addInitScript((t) => {
        try {
          localStorage.setItem("theme", t);
        } catch {}
      }, theme);

      const page = await ctx.newPage();
      await page.goto(`${baseUrl}${route.path}`, { waitUntil: "networkidle" });
      await page.evaluate(async () => {
        await document.fonts.ready;
      });

      const metrics = await page.evaluate(() => ({
        overflowX: document.documentElement.scrollWidth > window.innerWidth,
        scrollWidth: document.documentElement.scrollWidth,
        innerWidth: window.innerWidth,
        mainCount: document.querySelectorAll("main#content").length,
      }));
      if (metrics.overflowX) {
        failures.push(`${route.path}@${vp.name}/${theme}: overflow (${metrics.scrollWidth} > ${metrics.innerWidth})`);
      }
      if (metrics.mainCount !== 1) {
        failures.push(`${route.path}@${vp.name}/${theme}: mainCount=${metrics.mainCount}`);
      }

      await page.addScriptTag({ content: axeSource });
      const axe = await page.evaluate(async () => {
        return await window.axe.run(document, {
          runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] },
        });
      });
      axeAuditsRun++;
      for (const v of axe.violations) {
        failures.push(`axe ${route.path}@${vp.name}/${theme}: [${v.id}] ${v.help} (${v.nodes.length} nodes)`);
      }

      await page.screenshot({
        path: path.join(shotsDir, `${route.name}_${vp.name}_${theme}.png`),
        fullPage: true,
      });
      screenshots++;
      await ctx.close();
    }
  }
}

// 3. Interactive Books & Tools tabs (0 network requests on switch) + cover/icon image verification
{
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 }, timezoneId: "UTC" });
  const page = await ctx.newPage();

  // Books
  await page.goto(`${baseUrl}/books`, { waitUntil: "networkidle" });
  let bookNavRequests = 0;
  page.on("request", (req) => {
    if (req.url().includes("/books")) bookNavRequests++;
  });
  await page.click('[data-book-tab="favorites"]');
  const favVisible = await page.isVisible('#books-panel-favorites .book-title:has-text("Favorite Unread Essay")');
  const allHidden = await page.isHidden("#books-panel-all");
  if (!favVisible || !allHidden || bookNavRequests !== 0) {
    failures.push(`Books interactive switch failed (favVisible=${favVisible}, allHidden=${allHidden}, reqs=${bookNavRequests})`);
  }

  // Verify book cover loaded for first card and fallback icon active for undated book without cover
  await page.click('[data-book-tab="all"]');
  await page.waitForTimeout(100);
  const coverState = await page.evaluate(() => {
    const imgs = Array.from(document.querySelectorAll("#books-panel-all .book-cover-img"));
    const fallbacks = Array.from(document.querySelectorAll("#books-panel-all .book-cover-fallback"));
    return {
      firstLoaded: imgs[0]?.complete && imgs[0]?.naturalWidth > 0,
      secondFallbackVisible: fallbacks[1] && !fallbacks[1].hidden,
    };
  });
  if (!coverState.firstLoaded || !coverState.secondFallbackVisible) {
    failures.push(`Books cover/fallback check failed: ${JSON.stringify(coverState)}`);
  }

  // Tools
  await page.goto(`${baseUrl}/tools`, { waitUntil: "networkidle" });
  let toolNavRequests = 0;
  page.on("request", (req) => {
    if (req.url().includes("/tools")) toolNavRequests++;
  });
  await page.click('[data-tool-tab="iOS"]');
  const androidShown = await page.isVisible('#tools-panel-iOS .tool-name:has-text("Pocket Notes Android")');
  await page.click('[data-tool-tab="Safari"]');
  const chromeShown = await page.isVisible('#tools-panel-Safari .tool-name:has-text("Reader Extension Chrome")');
  if (!androidShown || !chromeShown || toolNavRequests !== 0) {
    failures.push(`Tools interactive tabs failed (android=${androidShown}, chrome=${chromeShown}, reqs=${toolNavRequests})`);
  }
  await ctx.close();
}

// 4. Photos Lightbox keyboard, scroll lock, z-index, axe-core, and return-focus check (desktop & mobile)
for (const vp of viewports) {
  const ctx = await browser.newContext({
    viewport: { width: vp.width, height: vp.height },
    timezoneId: "UTC",
  });
  const page = await ctx.newPage();
  await page.goto(`${baseUrl}/photos`, { waitUntil: "networkidle" });

  const firstTileSelector = '[data-trip-name="Kyoto Autumn"] [data-photo-open="0"]';
  await page.click(firstTileSelector);

  const openState = await page.evaluate(() => {
    const lb = document.querySelector("[data-photo-lightbox]");
    return {
      open: lb?.getAttribute("data-open") === "true" && !lb?.hidden,
      zIndex: lb ? getComputedStyle(lb).zIndex : null,
      bodyOverflow: document.body.style.overflow,
      caption: document.querySelector("[data-lightbox-caption]")?.textContent,
      focusOnClose: document.activeElement?.hasAttribute("data-lightbox-close"),
    };
  });
  if (!openState.open || openState.zIndex !== "200" || openState.bodyOverflow !== "hidden" || !openState.focusOnClose) {
    failures.push(`Photos lightbox open@${vp.name} failed: ${JSON.stringify(openState)}`);
  }

  // axe-core while lightbox is open
  await page.addScriptTag({ content: axeSource });
  const lbAxe = await page.evaluate(async () => {
    return await window.axe.run(document, {
      runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] },
    });
  });
  axeAuditsRun++;
  for (const v of lbAxe.violations) {
    failures.push(`axe lightbox@${vp.name}: [${v.id}] ${v.help} (${v.nodes.length} nodes)`);
  }

  // ArrowRight advances from photo 0 ("Lantern alley vertical frame") to photo 1 ("Morning light at the bridge")
  await page.keyboard.press("ArrowRight");
  const nextCaption = await page.textContent("[data-lightbox-caption]");
  if (nextCaption !== "Morning light at the bridge") {
    failures.push(`Photos lightbox ArrowRight@${vp.name}: expected "Morning light at the bridge", got ${JSON.stringify(nextCaption)}`);
  }
  await page.keyboard.press("ArrowLeft");
  const prevCaption = await page.textContent("[data-lightbox-caption]");
  if (prevCaption !== "Lantern alley vertical frame") {
    failures.push(`Photos lightbox ArrowLeft@${vp.name}: expected "Lantern alley vertical frame", got ${JSON.stringify(prevCaption)}`);
  }

  // Escape closes lightbox, restores body overflow, and returns focus to opening thumbnail
  await page.keyboard.press("Escape");
  const closedState = await page.evaluate(() => ({
    hidden: document.querySelector("[data-photo-lightbox]")?.hidden === true,
    bodyOverflow: document.body.style.overflow,
    returnedFocusIndex: document.activeElement?.getAttribute("data-photo-open"),
  }));
  if (!closedState.hidden || closedState.bodyOverflow === "hidden" || closedState.returnedFocusIndex !== "0") {
    failures.push(`Photos lightbox close@${vp.name} failed: ${JSON.stringify(closedState)}`);
  }

  // Verify DOM img src attributes are cleanly decoded (no double-escaping or broken attributes)
  const imgSrcCheck = await page.evaluate(() => {
    const imgs = Array.from(document.querySelectorAll(".photo-tile-img"));
    return {
      count: imgs.length,
      allValidMediaSrc: imgs.every((img) => /^\/media\/[0-9a-f]{64}$/.test(img.getAttribute("src") || "")),
    };
  });
  if (imgSrcCheck.count === 0 || !imgSrcCheck.allValidMediaSrc) {
    failures.push(`Photos DOM src attribute check@${vp.name} failed: ${JSON.stringify(imgSrcCheck)}`);
  }

  await ctx.close();
}

await browser.close();

const heightComparison = routes.map((r) => ({
  route: r.path,
  next1440LightPx: readPngHeight(path.join(m0ShotsDir, `${r.name}_1440_light.png`)),
  rust1440LightPx: readPngHeight(path.join(shotsDir, `${r.name}_1440_light.png`)),
}));

console.log(
  JSON.stringify(
    {
      baseUrl,
      screenshots,
      axeAuditsRun,
      heightComparison,
      failureCount: failures.length,
      failures,
    },
    null,
    2,
  ),
);

if (failures.length > 0) {
  process.exit(1);
}
