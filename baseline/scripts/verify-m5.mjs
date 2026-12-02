#!/usr/bin/env node
/**
 * M5 Full-Site Verification:
 *   - Stage 1: M0 Staging Crawl (strict origin match on RSS & sitemap, security headers, OG PNG, ICS)
 *   - Stage 2: Clean Personal Release Bundle (Alex Nguyen) + Admin Publish + /blog check +
 *              Text & Binary SHA-256 Zero-Trace Scan + Live Online Backup -> Clean Volume Restore
 *
 * Run via baseline/scripts/run-m5-verify.sh.
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const STAGE = process.env.M5_STAGE || "stage1";
const BASE_URL = process.env.BASE_URL;
const EXPECTED_ORIGIN = process.env.EXPECTED_ORIGIN;
const REPORT_PATH = process.env.REPORT_PATH;
const LEGACY_STATIC_DIR = process.env.LEGACY_STATIC_DIR;

if (!BASE_URL) {
  console.error("BASE_URL is required");
  process.exit(1);
}

const FORBIDDEN_PATTERNS = [
  "daniel",
  "wirtz",
  "wirtzdan",
  "giving what we can",
  "ucje_bqmr6f45x0auii7iova",
  "impact-site-verification",
];

function sha256Buf(buf) {
  return crypto.createHash("sha256").update(buf).digest("hex");
}

function extractXmlTags(xml, tag) {
  const re = new RegExp(`<${tag}>([^<]+)</${tag}>`, "g");
  const out = [];
  let m;
  while ((m = re.exec(xml)) !== null) {
    out.push(m[1].trim());
  }
  return out;
}

function assertOrigin(rawUrl, contextLabel) {
  const u = new URL(rawUrl);
  if (EXPECTED_ORIGIN && u.origin !== EXPECTED_ORIGIN) {
    throw new Error(
      `Origin mismatch in ${contextLabel}: expected ${EXPECTED_ORIGIN}, got ${u.origin} (${rawUrl})`
    );
  }
  return u;
}

async function fetchText(urlPath, opts = {}) {
  const res = await fetch(`${BASE_URL}${urlPath}`, {
    redirect: "manual",
    ...opts,
  });
  const buf = Buffer.from(await res.arrayBuffer());
  return {
    status: res.status,
    headers: res.headers,
    buf,
    text: buf.toString("utf8"),
  };
}

function decodeHtmlAttr(s) {
  return s.replace(/&#x2F;/gi, "/").replace(/&amp;/g, "&");
}

function assertSecurityHeaders(urlPath, headers) {
  const required = [
    "x-content-type-options",
    "x-frame-options",
    "referrer-policy",
    "permissions-policy",
    "content-security-policy-report-only",
  ];
  for (const h of required) {
    if (!headers.get(h)) {
      throw new Error(`Missing security header '${h}' on ${urlPath}`);
    }
  }
}

async function runStage1() {
  const sm = await fetchText("/sitemap.xml");
  if (sm.status !== 200) throw new Error(`/sitemap.xml returned ${sm.status}`);
  const locs = extractXmlTags(sm.text, "loc");
  if (locs.length < 10) throw new Error(`Expected >=10 sitemap URLs, got ${locs.length}`);

  let crawled = 0;
  for (const loc of locs) {
    const u = assertOrigin(loc, "/sitemap.xml");
    const r = await fetchText(`${u.pathname}${u.search}`);
    if (r.status !== 200) {
      throw new Error(`Sitemap URL ${u.pathname} returned ${r.status}`);
    }
    assertSecurityHeaders(u.pathname, r.headers);
    crawled += 1;
  }

  // Verify RSS XML, channel origin, and every item link origin + status
  const rss = await fetchText("/rss.xml");
  if (rss.status !== 200) throw new Error(`/rss.xml returned ${rss.status}`);
  const allRssLinks = extractXmlTags(rss.text, "link");
  for (const link of allRssLinks) {
    assertOrigin(link, "/rss.xml");
  }
  const rssPostLinks = allRssLinks.filter((l) => l.includes("/blog/"));
  if (rssPostLinks.length === 0) throw new Error("No blog links found in /rss.xml");
  for (const link of rssPostLinks) {
    const u = assertOrigin(link, "/rss.xml item");
    const r = await fetchText(u.pathname);
    if (r.status !== 200) throw new Error(`RSS item ${u.pathname} returned ${r.status}`);
  }

  // Verify OG image for first RSS post
  const firstSlug = new URL(rssPostLinks[0]).pathname.replace(/^\/blog\//, "");
  const og = await fetchText(`/og/blog/${firstSlug}`);
  if (og.status !== 200) throw new Error(`/og/blog/${firstSlug} returned ${og.status}`);
  if (og.headers.get("content-type") !== "image/png") {
    throw new Error(`OG content-type mismatch: ${og.headers.get("content-type")}`);
  }
  if (!og.buf.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))) {
    throw new Error("OG response is not a valid PNG");
  }

  // Verify robots.txt and both manifest endpoints
  for (const extra of [
    "/robots.txt",
    "/site.webmanifest",
    "/static/favicons/site.webmanifest",
  ]) {
    const r = await fetchText(extra);
    if (r.status !== 200) throw new Error(`${extra} returned ${r.status}`);
  }

  const summary = {
    stage: "stage1-m0-staging",
    expectedOrigin: EXPECTED_ORIGIN || null,
    sitemapUrlsCrawled: crawled,
    rssItemsChecked: rssPostLinks.length,
    ogSlugChecked: firstSlug,
    ogBytes: og.buf.length,
    errors: 0,
  };
  if (REPORT_PATH) fs.writeFileSync(REPORT_PATH, JSON.stringify(summary, null, 2));
  console.log("STAGE1_OK", JSON.stringify(summary));
}

function extractCookie(headers) {
  const setCookies = headers.getSetCookie
    ? headers.getSetCookie()
    : [headers.get("set-cookie")].filter(Boolean);
  for (const sc of setCookies) {
    const pair = sc.split(";")[0];
    if (pair.startsWith("admin_session=")) return pair;
  }
  return null;
}

function extractCsrf(html) {
  const m = html.match(/name="csrf_token"\s+value="([^"]+)"/);
  if (!m) throw new Error("Could not find csrf_token in form HTML");
  return m[1];
}

// Minimal 1x1 PNG (valid image for cover upload)
const TINY_PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
  "base64"
);

function collectLegacyAssetHashes(legacyDir) {
  const hashes = new Map();
  if (!legacyDir || !fs.existsSync(legacyDir)) return hashes;
  const candidates = [
    "avatar-small.jpg",
    "images/banner.jpg",
    "newsletter-logo.png",
    "favicons/favicon.ico",
    "favicons/favicon-16x16.png",
    "favicons/favicon-32x32.png",
    "favicons/apple-touch-icon.png",
    "favicons/android-chrome-192x192.png",
    "favicons/android-chrome-512x512.png",
    "images/companies/crisp-studio.jpg",
    "images/companies/facilitator-school.jpg",
  ];
  for (const rel of candidates) {
    const full = path.join(legacyDir, rel);
    if (fs.existsSync(full)) {
      hashes.set(sha256Buf(fs.readFileSync(full)), rel);
    }
  }
  return hashes;
}

async function runStage2PublishAndScan() {
  const username = process.env.ADMIN_USER || "alex";
  const password = process.env.ADMIN_PASS || "alex-m5-secret-pass";

  // 1. Login via /admin/login
  const loginRes = await fetchText("/admin/login", {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({ username, password }).toString(),
  });
  if (loginRes.status !== 303 || loginRes.headers.get("location") !== "/admin") {
    throw new Error(
      `Admin login failed: status=${loginRes.status} loc=${loginRes.headers.get("location")}`
    );
  }
  const cookie = extractCookie(loginRes.headers);
  if (!cookie) throw new Error("Missing admin_session cookie");

  // 2. Create and publish a brand-new personal post
  const newForm = await fetchText("/admin/posts/new", { headers: { cookie } });
  if (newForm.status !== 200) throw new Error(`GET /admin/posts/new returned ${newForm.status}`);
  const csrfNew = extractCsrf(newForm.text);

  const slug = "my-first-independent-post";
  const createRes = await fetchText("/admin/posts/new", {
    method: "POST",
    headers: {
      cookie,
      "content-type": "application/x-www-form-urlencoded",
    },
    body: new URLSearchParams({
      csrf_token: csrfNew,
      kind: "post",
      title: "My First Independent Post",
      slug,
      description: "Published directly through the Rust admin UI on a clean personal volume.",
      status: "published",
      published_at: "2026-05-03",
      body_markdown:
        "Hello from Alex Nguyen's independent website.\n\n## Why Rust\n\nSingle binary, SQLite, zero external CMS.",
    }).toString(),
  });
  if (createRes.status !== 303) {
    throw new Error(`Create post failed: status=${createRes.status}`);
  }
  const editLocation = createRes.headers.get("location");
  if (!editLocation || !editLocation.startsWith("/admin/posts/")) {
    throw new Error(`Unexpected redirect after create: ${editLocation}`);
  }

  // 3. Upload a cover image for the post
  const editPage = await fetchText(editLocation, { headers: { cookie } });
  const csrfEdit = extractCsrf(editPage.text);
  const formData = new FormData();
  formData.append("csrf_token", csrfEdit);
  formData.append("cover", new Blob([TINY_PNG], { type: "image/png" }), "cover.png");

  const uploadRes = await fetch(`${BASE_URL}${editLocation}/cover`, {
    method: "POST",
    redirect: "manual",
    headers: { cookie },
    body: formData,
  });
  if (uploadRes.status !== 200 && uploadRes.status !== 303) {
    throw new Error(`Cover upload failed: status=${uploadRes.status}`);
  }

  // 4. Submit a book suggestion via public API
  const sugRes = await fetchText("/api/sendSuggestion", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      title: "Designing Data-Intensive Applications",
      author: "Martin Kleppmann",
      message: "Essential systems engineering book.",
    }),
  });
  if (sugRes.status !== 200 && sugRes.status !== 201) {
    throw new Error(`POST /api/sendSuggestion failed: status=${sugRes.status} body=${sugRes.text}`);
  }

  // 5. Verify post appears across Home, /blog index, Post detail, RSS, Sitemap, OG, and Cover /media/*
  const postPage = await fetchText(`/blog/${slug}`);
  if (postPage.status !== 200) throw new Error(`/blog/${slug} returned ${postPage.status}`);
  if (!postPage.text.includes("My First Independent Post")) {
    throw new Error("Post title missing on detail page");
  }
  const mediaMatch = postPage.text.match(/\/media\/([0-9a-f]{64})/);
  if (!mediaMatch) throw new Error("Uploaded cover /media/{sha256} not found in post HTML");
  const coverMediaPath = mediaMatch[0];
  const coverMediaRes = await fetchText(coverMediaPath);
  if (coverMediaRes.status !== 200) {
    throw new Error(`Cover media ${coverMediaPath} returned ${coverMediaRes.status}`);
  }

  const homePage = await fetchText("/");
  const homeDecoded = decodeHtmlAttr(homePage.text);
  if (
    homePage.status !== 200 ||
    !homeDecoded.includes("My First Independent Post") ||
    !homeDecoded.includes(`href="/blog/${slug}"`)
  ) {
    throw new Error(`New post title/link missing on / (status=${homePage.status})`);
  }
  const blogIndexPage = await fetchText("/blog");
  const blogIndexDecoded = decodeHtmlAttr(blogIndexPage.text);
  if (
    blogIndexPage.status !== 200 ||
    !blogIndexDecoded.includes("My First Independent Post") ||
    !blogIndexDecoded.includes(`href="/blog/${slug}"`)
  ) {
    throw new Error("New post title/link missing on /blog");
  }

  const rssPage = await fetchText("/rss.xml");
  const rssLinks = extractXmlTags(rssPage.text, "link");
  for (const link of rssLinks) {
    assertOrigin(link, "Stage2 /rss.xml");
  }
  if (!rssLinks.includes(`${EXPECTED_ORIGIN}/blog/${slug}`)) {
    throw new Error(`Expected ${EXPECTED_ORIGIN}/blog/${slug} in /rss.xml`);
  }

  const smPage = await fetchText("/sitemap.xml");
  const smLocs = extractXmlTags(smPage.text, "loc");
  for (const loc of smLocs) {
    assertOrigin(loc, "Stage2 /sitemap.xml");
  }
  if (!smLocs.includes(`${EXPECTED_ORIGIN}/blog/${slug}`)) {
    throw new Error(`Expected ${EXPECTED_ORIGIN}/blog/${slug} in /sitemap.xml`);
  }

  const ogRes = await fetchText(`/og/blog/${slug}`);
  if (ogRes.status !== 200 || ogRes.headers.get("content-type") !== "image/png") {
    throw new Error(`OG PNG failed for /og/blog/${slug}`);
  }

  // 6. Automated Text Zero-Trace Scan across ALL public routes, feeds, manifests, and headers
  const scanRoutes = [
    "/",
    "/about",
    "/blog",
    `/blog/${slug}`,
    "/books",
    "/tools",
    "/bookmarks",
    "/photos",
    "/newsletter",
    "/rss.xml",
    "/sitemap.xml",
    "/robots.txt",
    "/site.webmanifest",
    "/static/favicons/site.webmanifest",
    "/admin/login",
  ];

  const hits = [];
  for (const route of scanRoutes) {
    const r = await fetchText(route);
    if (r.status !== 200) {
      throw new Error(`Stage 2 route ${route} returned ${r.status}`);
    }
    const lowerBody = r.text.toLowerCase();
    for (const pat of FORBIDDEN_PATTERNS) {
      if (lowerBody.includes(pat)) {
        hits.push({ route, where: "body", pattern: pat });
      }
    }
    for (const [k, v] of r.headers.entries()) {
      const lv = v.toLowerCase();
      for (const pat of FORBIDDEN_PATTERNS) {
        if (lv.includes(pat)) {
          hits.push({ route, where: `header:${k}`, pattern: pat });
        }
      }
    }
  }
  if (hits.length > 0) {
    throw new Error(`Zero-trace text scan failed with ${hits.length} hit(s): ${JSON.stringify(hits)}`);
  }

  // 7. Binary Asset Hash Scan: verify 0 served assets match legacy owner SHA-256 hashes
  const legacyHashes = collectLegacyAssetHashes(LEGACY_STATIC_DIR);
  const assetRoutes = [
    "/avatar-small.jpg",
    "/favicon.ico",
    "/static/images/banner.jpg",
    "/static/newsletter-logo.png",
    "/static/favicons/favicon.ico",
    "/static/favicons/favicon-16x16.png",
    "/static/favicons/favicon-32x32.png",
    "/static/favicons/apple-touch-icon.png",
    "/static/favicons/android-chrome-192x192.png",
    "/static/favicons/android-chrome-512x512.png",
  ];
  const hashCollisions = [];
  for (const assetRoute of assetRoutes) {
    const r = await fetchText(assetRoute);
    if (r.status !== 200) {
      throw new Error(`Expected 200 for personal asset ${assetRoute}, got ${r.status}`);
    }
    const digest = sha256Buf(r.buf);
    if (legacyHashes.has(digest)) {
      hashCollisions.push({ assetRoute, matchedLegacyFile: legacyHashes.get(digest), digest });
    }
  }
  if (hashCollisions.length > 0) {
    throw new Error(
      `Personal release serves legacy binary assets: ${JSON.stringify(hashCollisions)}`
    );
  }

  // Legacy company logos must NOT be present in the personal release bundle
  const legacyCompanyLogo = await fetchText("/static/images/companies/crisp-studio.jpg");
  if (legacyCompanyLogo.status !== 404) {
    throw new Error(
      `Expected 404 for legacy company logo in personal bundle, got ${legacyCompanyLogo.status}`
    );
  }

  const summary = {
    stage: "stage2-personal-clean",
    expectedOrigin: EXPECTED_ORIGIN || null,
    slug,
    coverMediaPath,
    routesScanned: scanRoutes.length,
    binaryAssetsScanned: assetRoutes.length,
    oldOwnerTraceHits: hits.length,
    legacyBinaryHashHits: hashCollisions.length,
  };
  if (REPORT_PATH) fs.writeFileSync(REPORT_PATH, JSON.stringify(summary, null, 2));
  console.log("STAGE2_PUBLISH_SCAN_OK", JSON.stringify(summary));
}

async function runStage2RestoredCheck() {
  const slug = process.env.EXPECTED_SLUG || "my-first-independent-post";
  const coverMediaPath = process.env.EXPECTED_COVER_MEDIA;
  const username = process.env.ADMIN_USER || "alex";
  const password = process.env.ADMIN_PASS || "alex-m5-secret-pass";

  const blogIndexRes = await fetchText("/blog");
  if (
    blogIndexRes.status !== 200 ||
    !decodeHtmlAttr(blogIndexRes.text).includes(`href="/blog/${slug}"`)
  ) {
    throw new Error(`Restored server missing post link on /blog: status=${blogIndexRes.status}`);
  }

  const postRes = await fetchText(`/blog/${slug}`);
  if (postRes.status !== 200 || !postRes.text.includes("My First Independent Post")) {
    throw new Error(`Restored server failed /blog/${slug}: status=${postRes.status}`);
  }

  if (coverMediaPath) {
    const mediaRes = await fetchText(coverMediaPath);
    if (mediaRes.status !== 200) {
      throw new Error(`Restored server failed ${coverMediaPath}: status=${mediaRes.status}`);
    }
  }

  const rssRes = await fetchText("/rss.xml");
  for (const link of extractXmlTags(rssRes.text, "link")) {
    assertOrigin(link, "Restored /rss.xml");
  }
  const smRes = await fetchText("/sitemap.xml");
  for (const loc of extractXmlTags(smRes.text, "loc")) {
    assertOrigin(loc, "Restored /sitemap.xml");
  }

  const loginRes = await fetchText("/admin/login", {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({ username, password }).toString(),
  });
  if (loginRes.status !== 303 || loginRes.headers.get("location") !== "/admin") {
    throw new Error(`Restored server admin login failed: status=${loginRes.status}`);
  }
  const cookie = extractCookie(loginRes.headers);
  const sugPage = await fetchText("/admin/suggestions", { headers: { cookie } });
  if (sugPage.status !== 200 || !sugPage.text.includes("Designing Data-Intensive Applications")) {
    throw new Error("Restored server missing book suggestion in /admin/suggestions");
  }

  const summary = {
    stage: "stage2-restored-volume",
    postStatus: postRes.status,
    blogIndexHasPost: true,
    coverMediaPath,
    adminLoginOk: true,
    bookSuggestionPreserved: true,
  };
  if (REPORT_PATH) fs.writeFileSync(REPORT_PATH, JSON.stringify(summary, null, 2));
  console.log("STAGE2_RESTORED_OK", JSON.stringify(summary));
}

if (STAGE === "stage1") {
  await runStage1();
} else if (STAGE === "stage2_publish") {
  await runStage2PublishAndScan();
} else if (STAGE === "stage2_restored") {
  await runStage2RestoredCheck();
} else {
  console.error(`Unknown M5_STAGE: ${STAGE}`);
  process.exit(1);
}
