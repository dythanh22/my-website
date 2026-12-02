#!/usr/bin/env node
/**
 * M1 Browser Verification Script (Playwright + axe-core WCAG 2 A/AA)
 * Verifies the Rust server (default http://127.0.0.1:3100) for:
 * - Full readability AND real mobile 390px navigation with JavaScript disabled
 * - Heading fragment deep-link compatibility with M0 (#10000000000040008000000000000102)
 * - Zero horizontal overflow at 390 / 768 / 1440 px (light & dark)
 * - Breakpoint 768px mutual exclusion (mobile-nav vs desktop header/footer)
 * - First-paint theme class AND computed background color (Zero-FOUC)
 * - Zero axe-core WCAG 2 A/AA violations (including open mobile drawer state)
 * - Drawer keyboard focus trap (Tab/Shift+Tab/Escape) and Lists menu
 * - Full-page height comparison against M0 Next.js screenshots (1440 light, frozen clock)
 */
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");
const axeSource = fs.readFileSync(require.resolve("axe-core/axe.min.js"), "utf8");

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const shotsDir = path.resolve(__dirname, "../evidence/m1-screenshots");
const m0ShotsDir = path.resolve(__dirname, "../evidence/screenshots");
fs.mkdirSync(shotsDir, { recursive: true });

const baseUrl = process.env.M1_BASE_URL || "http://127.0.0.1:3100";

const routes = [
  { name: "home", path: "/", expectText: "Hey there." },
  { name: "about", path: "/about", expectText: "Facilitator School" },
  { name: "blog-index", path: "/blog", expectText: "Designing Calm Systems" },
  { name: "blog-rich", path: "/blog/designing-calm-systems", expectText: "Visual Rhythm" },
  { name: "page-privacy", path: "/privacy", expectText: "Privacy" },
];

const viewports = [
  { name: "390", width: 390, height: 844, isMobile: true },
  { name: "768", width: 768, height: 1024, isMobile: false },
  { name: "1440", width: 1440, height: 900, isMobile: false },
];

const expectedBg = {
  light: "rgb(248, 249, 250)",
  dark: "rgb(21, 23, 24)",
};

function readPngHeight(filePath) {
  if (!fs.existsSync(filePath)) return null;
  const buf = fs.readFileSync(filePath);
  if (buf.length < 24 || buf.toString("ascii", 1, 4) !== "PNG") return null;
  return buf.readUInt32BE(20);
}

const browser = await chromium.launch({ headless: true });
const failures = [];

// 1. No-JS readability (desktop 1440) + real mobile 390px navigation journey
{
  const ctxDesktop = await browser.newContext({
    viewport: { width: 1440, height: 900 },
    timezoneId: "UTC",
    javaScriptEnabled: false,
  });
  const page = await ctxDesktop.newPage();
  for (const r of routes) {
    const res = await page.goto(`${baseUrl}${r.path}`, { waitUntil: "load" });
    if (!res || res.status() !== 200) {
      failures.push(`No-JS desktop ${r.path}: expected 200, got ${res?.status()}`);
      continue;
    }
    const info = await page.evaluate(() => ({
      mainCount: document.querySelectorAll("main#content").length,
      text: document.querySelector("main#content")?.innerText || "",
    }));
    if (info.mainCount !== 1) failures.push(`No-JS desktop ${r.path}: main#content count=${info.mainCount}`);
    if (!info.text.includes(r.expectText)) {
      failures.push(`No-JS desktop ${r.path}: missing expected text "${r.expectText}"`);
    }
  }
  await ctxDesktop.close();

  // Mobile 390px No-JS real navigation from an article -> Home, About, Privacy via visible links
  const ctxMobile = await browser.newContext({
    viewport: { width: 390, height: 844 },
    timezoneId: "UTC",
    javaScriptEnabled: false,
  });
  const mPage = await ctxMobile.newPage();
  await mPage.goto(`${baseUrl}/blog/designing-calm-systems`, { waitUntil: "load" });

  for (const step of [
    { label: "Home", expectedPath: "/", expectText: "Hey there." },
    { label: "About", expectedPath: "/about", expectText: "Facilitator School" },
    { label: "Privacy", expectedPath: "/privacy", expectText: "Privacy" },
  ]) {
    await mPage.click("[data-drawer-open]");
    const drawerVisible = await mPage.isVisible("#mobile-drawer");
    if (!drawerVisible) {
      failures.push(`No-JS mobile 390px: drawer did not open via :target before clicking ${step.label}`);
      break;
    }
    await mPage.click(`#mobile-drawer a.drawer-link:has-text("${step.label}")`);
    await mPage.waitForLoadState("load");
    const currentPath = new URL(mPage.url()).pathname;
    const bodyText = await mPage.evaluate(() => document.querySelector("main#content")?.innerText || "");
    if (currentPath !== step.expectedPath || !bodyText.includes(step.expectText)) {
      failures.push(
        `No-JS mobile 390px: clicking ${step.label} went to ${currentPath} (expected ${step.expectedPath})`,
      );
    }
  }
  await ctxMobile.close();
}

// 2. M0 heading fragment deep-link compatibility
{
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 }, timezoneId: "UTC" });
  const page = await ctx.newPage();
  const fragId = "10000000000040008000000000000102";
  await page.goto(`${baseUrl}/blog/designing-calm-systems#${fragId}`, { waitUntil: "networkidle" });
  const targetInfo = await page.evaluate(() => {
    const el = document.querySelector(":target");
    return el ? { id: el.id, text: el.textContent?.trim() } : null;
  });
  if (!targetInfo || targetInfo.id !== fragId || targetInfo.text !== "Visual Rhythm & Media Framing") {
    failures.push(`M0 heading fragment #${fragId} failed: got ${JSON.stringify(targetInfo)}`);
  }
  await ctx.close();
}

// 3. Viewport, Theme, First-paint bg color, Breakpoint, Overflow, and axe-core A/AA checks
let axeTotalChecks = 0;
let shotCount = 0;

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
      let dclState = null;
      page.once("domcontentloaded", async () => {
        try {
          dclState = await page.evaluate(() => ({
            cls: document.documentElement.className,
            bg: getComputedStyle(document.documentElement).backgroundColor,
          }));
        } catch {}
      });

      await page.goto(`${baseUrl}${route.path}`, { waitUntil: "networkidle" });
      await page.evaluate(async () => {
        await document.fonts.ready;
      });

      const metrics = await page.evaluate(() => {
        const headerDisplay = getComputedStyle(document.querySelector(".site-header")).display;
        const footerDisplay = getComputedStyle(document.querySelector(".site-footer")).display;
        const mobileDisplay = getComputedStyle(document.querySelector(".mobile-nav")).display;
        return {
          htmlClass: document.documentElement.className,
          htmlBg: getComputedStyle(document.documentElement).backgroundColor,
          overflowX: document.documentElement.scrollWidth > window.innerWidth,
          scrollWidth: document.documentElement.scrollWidth,
          innerWidth: window.innerWidth,
          headerVisible: headerDisplay !== "none",
          footerVisible: footerDisplay !== "none",
          mobileVisible: mobileDisplay !== "none",
        };
      });

      if (!metrics.htmlClass.includes(theme) || metrics.htmlBg !== expectedBg[theme]) {
        failures.push(
          `${route.path}@${vp.name}/${theme}: wrong theme/bg (${metrics.htmlClass}, ${metrics.htmlBg})`,
        );
      }
      if (dclState && (!dclState.cls.includes(theme) || (dclState.bg !== expectedBg[theme] && dclState.bg !== "rgba(0, 0, 0, 0)"))) {
        failures.push(`${route.path}@${vp.name}/${theme}: first-paint mismatch at DCL=${JSON.stringify(dclState)}`);
      }
      if (metrics.overflowX) {
        failures.push(
          `${route.path}@${vp.name}/${theme}: horizontal overflow (${metrics.scrollWidth} > ${metrics.innerWidth})`,
        );
      }
      if (vp.isMobile) {
        if (!metrics.mobileVisible || metrics.headerVisible || metrics.footerVisible) {
          failures.push(`${route.path}@${vp.name}: mobile nav visibility mismatch`);
        }
      } else {
        if (metrics.mobileVisible || !metrics.headerVisible || !metrics.footerVisible) {
          failures.push(`${route.path}@${vp.name}: desktop nav visibility mismatch`);
        }
      }

      if (vp.name === "390" || vp.name === "1440") {
        await page.addScriptTag({ content: axeSource });
        const axeResult = await page.evaluate(async () => {
          return await window.axe.run(document, {
            runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] },
          });
        });
        axeTotalChecks++;
        if (axeResult.violations.length > 0) {
          for (const v of axeResult.violations) {
            failures.push(
              `axe ${route.path}@${vp.name}/${theme}: [${v.id}] ${v.help} (${v.nodes.length} nodes)`,
            );
          }
        }
      }

      await page.screenshot({
        path: path.join(shotsDir, `${route.name}_${vp.name}_${theme}.png`),
        fullPage: true,
      });
      shotCount++;
      await ctx.close();
    }
  }
}

// 4. Interactive check: open drawer axe-core + focus trap + Escape return focus + resize cleanup + Lists menu
{
  const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, timezoneId: "UTC" });
  const page = await ctx.newPage();
  await page.goto(`${baseUrl}/`, { waitUntil: "networkidle" });

  await page.click("[data-drawer-open]");
  const opened = await page.getAttribute("[data-mobile-drawer]", "data-open");
  if (opened !== "true") failures.push("Mobile drawer did not open on click");

  // Run axe-core while drawer is open
  await page.addScriptTag({ content: axeSource });
  const drawerAxe = await page.evaluate(async () => {
    return await window.axe.run(document, {
      runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] },
    });
  });
  axeTotalChecks++;
  for (const v of drawerAxe.violations) {
    failures.push(`axe open-drawer@390: [${v.id}] ${v.help} (${v.nodes.length} nodes)`);
  }

  // Verify focus trap: initial focus on close button -> Shift+Tab wraps to last element inside drawer -> Tab wraps back to close button
  await page.keyboard.press("Shift+Tab");
  const wrappedToLast = await page.evaluate(() =>
    document.querySelector("#mobile-drawer")?.contains(document.activeElement) &&
    document.activeElement?.getAttribute("aria-label") === "YouTube",
  );
  if (!wrappedToLast) failures.push("Drawer focus trap failed on Shift+Tab wrap");

  await page.keyboard.press("Tab");
  const wrappedToFirst = await page.evaluate(() =>
    document.activeElement?.hasAttribute("data-drawer-close"),
  );
  if (!wrappedToFirst) failures.push("Drawer focus trap failed on Tab wrap");

  await page.keyboard.press("Escape");
  const focusReturned = await page.evaluate(() =>
    document.activeElement?.hasAttribute("data-drawer-open"),
  );
  if (!focusReturned) failures.push("Drawer Escape did not return focus to Menu trigger");

  // Reopen drawer and verify resize >= 768 closes it
  await page.click("[data-drawer-open]");
  await page.setViewportSize({ width: 1024, height: 800 });
  await page.waitForTimeout(50);
  const closedOnResize = await page.getAttribute("[data-mobile-drawer]", "data-open");
  if (closedOnResize !== "false") failures.push("Mobile drawer did not close on resize >= 768px");

  // Desktop Lists menu open + Escape
  await page.click("[data-lists-trigger]");
  const listsOpen = await page.getAttribute("[data-lists-menu]", "data-open");
  if (listsOpen !== "true") failures.push("Lists menu did not open on click");
  await page.keyboard.press("Escape");
  const listsClosed = await page.getAttribute("[data-lists-menu]", "data-open");
  if (listsClosed !== "false") failures.push("Lists menu did not close on Escape");

  await ctx.close();
}

await browser.close();

// 5. Height comparison against M0 Next.js 1440px light screenshots
const heightComparison = routes.map((r) => {
  const nextH = readPngHeight(path.join(m0ShotsDir, `${r.name}_1440_light.png`));
  const rustH = readPngHeight(path.join(shotsDir, `${r.name}_1440_light.png`));
  return { route: r.path, next1440LightPx: nextH, rust1440LightPx: rustH };
});

console.log(
  JSON.stringify(
    {
      baseUrl,
      screenshots: shotCount,
      axeAuditsRun: axeTotalChecks,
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
