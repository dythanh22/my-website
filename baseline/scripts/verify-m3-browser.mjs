import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");
const axeSource = fs.readFileSync(require.resolve("axe-core/axe.min.js"), "utf8");

const BASE_URL = process.env.M3_BASE_URL || "http://127.0.0.1:3103";
const OUT_DIR = path.resolve(
  path.dirname(new URL(import.meta.url).pathname),
  "../evidence/m3-screenshots",
);
fs.mkdirSync(OUT_DIR, { recursive: true });

function assert(cond, msg) {
  if (!cond) throw new Error(`Assertion failed: ${msg}`);
}

async function runAxe(page, label) {
  await page.addScriptTag({ content: axeSource });
  const results = await page.evaluate(async () => {
    return window.axe.run(document, {
      runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] },
    });
  });
  if (results.violations.length > 0) {
    const summary = results.violations
      .map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(" ")).join(", ")})`)
      .join("; ");
    throw new Error(`axe-core violations on ${label}: ${summary}`);
  }
  return results.passes.length;
}

async function checkOverflow(page, label) {
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  assert(overflow <= 1, `Horizontal overflow on ${label}: ${overflow}px`);
}

async function mockButtondownIframe(context) {
  await context.route("https://buttondown.email/**", async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "text/html; charset=utf-8",
      body: "<!doctype html><html lang='en'><body><h1>Sample Newsletter Issue</h1><p>Calm tools and essays.</p></body></html>",
    });
  });
}

async function main() {
  const browser = await chromium.launch({ headless: true });
  const summary = {
    screenshots: [],
    axeAudits: 0,
    checks: [],
  };

  try {
    // 1. Visual + a11y captures for /newsletter across desktop (1440) & mobile (390), light & dark
    for (const theme of ["light", "dark"]) {
      for (const width of [1440, 390]) {
        const context = await browser.newContext({
          viewport: { width, height: 900 },
          colorScheme: theme,
          timezoneId: "UTC",
        });
        await mockButtondownIframe(context);
        const page = await context.newPage();
        const errors = [];
        page.on("pageerror", (e) => errors.push(e.message));
        page.on("console", (msg) => {
          if (msg.type() === "error") errors.push(msg.text());
        });

        await page.goto(`${BASE_URL}/newsletter`, { waitUntil: "networkidle" });
        await page.evaluate(
          (t) => document.documentElement.setAttribute("data-theme", t),
          theme,
        );
        await checkOverflow(page, `/newsletter ${width}px ${theme}`);
        await runAxe(page, `/newsletter ${width}px ${theme}`);
        summary.axeAudits += 1;
        assert(errors.length === 0, `Console/page errors on /newsletter ${width}px ${theme}: ${errors.join("; ")}`);

        const shotPath = path.join(OUT_DIR, `newsletter-${width}-${theme}.png`);
        await page.screenshot({ path: shotPath, fullPage: true });
        summary.screenshots.push(path.basename(shotPath));
        await context.close();
      }
    }

    // 2. /newsletter preview interaction (JS enabled + No-JS :target fallback)
    {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      await mockButtondownIframe(context);
      const page = await context.newPage();
      await page.goto(`${BASE_URL}/newsletter`, { waitUntil: "networkidle" });
      const previewBox = page.locator("#newsletter-preview-frame");
      assert(!(await previewBox.isVisible()), "Preview box should start hidden");
      await page.locator("[data-newsletter-preview-open]").click();
      await previewBox.waitFor({ state: "visible", timeout: 3000 });
      const headerText = await page.locator(".newsletter-email-meta").innerText();
      assert(headerText.includes("Daniel Wirtz") && headerText.includes("you@email.com"), "Preview email header missing");
      await runAxe(page, "/newsletter preview open");
      summary.axeAudits += 1;
      summary.checks.push("newsletter-preview-js:ok");
      await context.close();
    }

    {
      const context = await browser.newContext({
        viewport: { width: 390, height: 844 },
        javaScriptEnabled: false,
      });
      await mockButtondownIframe(context);
      const page = await context.newPage();
      await page.goto(`${BASE_URL}/newsletter`, { waitUntil: "domcontentloaded" });
      await page.locator("[data-newsletter-preview-open]").click();
      const previewVisible = await page.locator("#newsletter-preview-frame").isVisible();
      assert(previewVisible, "Preview box must open via CSS :target when JS is disabled");
      summary.checks.push("newsletter-preview-nojs:ok");
      await context.close();
    }

    // 3. /newsletter AJAX subscribe flow: invalid -> success -> rate limit (429)
    {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      await mockButtondownIframe(context);
      const page = await context.newPage();
      await page.goto(`${BASE_URL}/newsletter`, { waitUntil: "networkidle" });

      const emailInput = page.locator("input[name='email']").first();
      const submitBtn = page.locator("form[data-subscribe-form] button[type='submit']").first();
      const errorBox = page.locator("[data-subscribe-error]").first();
      const successBox = page.locator("[data-subscribe-success]").first();

      // Invalid email client/server validation
      await emailInput.fill("not-an-email");
      await page.locator("form[data-subscribe-form]").first().evaluate((f) => {
        f.setAttribute("novalidate", "true");
      });
      await submitBtn.click();
      await errorBox.waitFor({ state: "visible", timeout: 3000 });
      assert((await errorBox.innerText()).includes("you@email.com"), "Expected invalid email error");

      // Upstream 302 redirect -> must display generic error message (never success!)
      await emailInput.fill("redirect@example.com");
      await submitBtn.click();
      await errorBox.waitFor({ state: "visible", timeout: 3000 });
      assert(
        (await errorBox.innerText()).includes("Something went wrong. Please try again later."),
        "Expected generic error on upstream 302 redirect",
      );
      assert(!(await successBox.isVisible()), "Success box must stay hidden on upstream 302");

      // Valid subscribe -> success status
      await emailInput.fill("reader1@example.com");
      await submitBtn.click();
      await successBox.waitFor({ state: "visible", timeout: 3000 });
      assert((await successBox.innerText()).includes("Success! Now check your email"), "Expected success message");
      summary.checks.push("subscribe-ui-valid-invalid-and-302:ok");

      // Exhaust remaining 5/10m rate limit (1 redirect + 1 valid already used = 2, so 3 more succeed then 6th hits 429)
      for (let i = 3; i <= 6; i += 1) {
        await page.goto(`${BASE_URL}/newsletter`, { waitUntil: "networkidle" });
        await page.locator("input[name='email']").first().fill(`reader${i}@example.com`);
        await page.locator("form[data-subscribe-form] button[type='submit']").first().click();
        if (i < 6) {
          await page.locator("[data-subscribe-success]").first().waitFor({ state: "visible", timeout: 3000 });
        } else {
          await page.locator("[data-subscribe-error]").first().waitFor({ state: "visible", timeout: 3000 });
          const rateMsg = await page.locator("[data-subscribe-error]").first().innerText();
          assert(rateMsg.includes("Too many requests"), `Expected 429 message, got: ${rateMsg}`);
        }
      }
      summary.checks.push("subscribe-ui-rate-limit-429:ok");
      await context.close();
    }

    // 4. /admin browser flow + axe-core WCAG 2 A/AA audit across login, dashboard, editor, preview, suggestions, security
    {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();

      await page.goto(`${BASE_URL}/admin/login`, { waitUntil: "networkidle" });
      await checkOverflow(page, "/admin/login 1440px");
      await runAxe(page, "/admin/login");
      summary.axeAudits += 1;
      const loginShot = path.join(OUT_DIR, "admin-login-1440-light.png");
      await page.screenshot({ path: loginShot, fullPage: true });
      summary.screenshots.push(path.basename(loginShot));

      await page.fill("#admin-username", "admin");
      await page.fill("#admin-password", "m3-browser-password");
      await Promise.all([
        page.waitForURL(`${BASE_URL}/admin`),
        page.click("button[type='submit']"),
      ]);
      await checkOverflow(page, "/admin 1440px");
      await runAxe(page, "/admin");
      summary.axeAudits += 1;
      const dashShot = path.join(OUT_DIR, "admin-dashboard-1440-light.png");
      await page.screenshot({ path: dashShot, fullPage: true });
      summary.screenshots.push(path.basename(dashShot));

      // Create draft -> preview in browser -> check /admin/suggestions & /admin/security
      await page.click("a[href='/admin/posts/new']");
      await page.waitForURL(`${BASE_URL}/admin/posts/new`);
      await runAxe(page, "/admin/posts/new");
      summary.axeAudits += 1;

      await page.fill("#post-title", "Playwright Draft Check");
      await page.fill("#post-slug", "playwright-draft-check");
      await page.fill("#post-body", "Previewing draft safely from admin.");
      await Promise.all([
        page.waitForURL(/\/admin\/posts\/.+/),
        page.click("button[type='submit']"),
      ]);
      await runAxe(page, "/admin/posts/{id}");
      summary.axeAudits += 1;

      await page.click("a[href='/admin/preview/blog/playwright-draft-check']");
      await page.waitForURL(`${BASE_URL}/admin/preview/blog/playwright-draft-check`);
      const previewText = await page.locator("main").innerText();
      assert(previewText.includes("Playwright Draft Check"), "Draft preview missing title");
      await runAxe(page, "/admin/preview/blog/playwright-draft-check");
      summary.axeAudits += 1;

      await page.goto(`${BASE_URL}/admin/suggestions`, { waitUntil: "networkidle" });
      await runAxe(page, "/admin/suggestions");
      summary.axeAudits += 1;

      await page.goto(`${BASE_URL}/admin/security`, { waitUntil: "networkidle" });
      await runAxe(page, "/admin/security");
      summary.axeAudits += 1;
      const secText = await page.locator("main").innerText();
      assert(secText.includes("Enable TOTP Two-Factor Authentication"), "2FA setup panel missing");

      summary.checks.push("admin-browser-flow-and-a11y:ok");
      await context.close();
    }

    console.log(JSON.stringify(summary, null, 2));
  } finally {
    await browser.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
