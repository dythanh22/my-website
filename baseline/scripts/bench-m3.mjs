import fs from "node:fs";
import zlib from "node:zlib";

const BASE_URL = process.env.BENCH_BASE_URL || "http://127.0.0.1:3104";
const SERVER_PID = Number(process.env.BENCH_SERVER_PID);

function readProcMemoryKb() {
  try {
    const status = fs.readFileSync(`/proc/${SERVER_PID}/status`, "utf8");
    const rssMatch = status.match(/^VmRSS:\s+(\d+)\s+kB$/m);
    const hwmMatch = status.match(/^VmHWM:\s+(\d+)\s+kB$/m);
    return {
      rssKb: rssMatch ? Number(rssMatch[1]) : 0,
      hwmKb: hwmMatch ? Number(hwmMatch[1]) : 0,
    };
  } catch {
    return { rssKb: 0, hwmKb: 0 };
  }
}

function toMiB(kb) {
  return Number((kb / 1024).toFixed(2));
}

function summarizeLatencies(latencies, errors) {
  const sorted = [...latencies].sort((a, b) => a - b);
  const pct = (p) => {
    if (sorted.length === 0) return 0;
    const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
    return Number(sorted[idx].toFixed(2));
  };
  return {
    count: sorted.length,
    errors,
    p50Ms: pct(50),
    p95Ms: pct(95),
    maxMs: pct(100),
  };
}

// Pure-Node deterministic PNG generator with realistic multi-megapixel dimensions & tEXt metadata
// so each upload forces real decode + metadata strip + re-encode + unique SHA-256 storage.
const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) {
      c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i += 1) {
    c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length, 0);
  const typeBuf = Buffer.from(type, "ascii");
  const crcBuf = Buffer.alloc(4);
  crcBuf.writeUInt32BE(crc32(Buffer.concat([typeBuf, data])), 0);
  return Buffer.concat([len, typeBuf, data, crcBuf]);
}

function generateRealisticPng(width, height, seed) {
  const stride = 1 + width * 3;
  const raw = Buffer.alloc(stride * height);
  for (let y = 0; y < height; y += 1) {
    const rowOff = y * stride;
    raw[rowOff] = 0; // filter None
    for (let x = 0; x < width; x += 1) {
      const px = rowOff + 1 + x * 3;
      raw[px] = (x * 7 + y * 3 + seed * 37) & 0xff;
      raw[px + 1] = (x * 5 + y * 11 + seed * 53) & 0xff;
      raw[px + 2] = ((x ^ y) + seed * 71) & 0xff;
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 2; // RGB
  const idat = zlib.deflateSync(raw, { level: 1 });
  // Include a tEXt chunk so the media pipeline must actually decode, strip metadata, and re-encode!
  const textChunk = pngChunk("tEXt", Buffer.from(`Comment\0bench-upload-${seed}`));
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    pngChunk("IHDR", ihdr),
    textChunk,
    pngChunk("IDAT", idat),
    pngChunk("IEND", Buffer.alloc(0)),
  ]);
}

function startRssSampler(intervalMs = 25) {
  let maxSampledRssKb = 0;
  let maxHwmKb = 0;
  let samples = 0;
  const sample = () => {
    const { rssKb, hwmKb } = readProcMemoryKb();
    if (rssKb > 0) {
      maxSampledRssKb = Math.max(maxSampledRssKb, rssKb);
      maxHwmKb = Math.max(maxHwmKb, hwmKb);
      samples += 1;
    }
  };
  sample();
  const timer = setInterval(sample, intervalMs);
  return {
    stop() {
      clearInterval(timer);
      sample();
      return {
        samples,
        peakSampledRssMiB: toMiB(maxSampledRssKb),
        kernelVmHwmMiB: toMiB(maxHwmKb),
      };
    },
  };
}

function extractValue(html, name) {
  const m = html.match(new RegExp(`name="${name}"[^>]*value="([^"]+)"`));
  return m ? m[1] : null;
}

async function main() {
  const idle = readProcMemoryKb();

  const readRoutes = [
    "/",
    "/about",
    "/blog",
    "/blog/designing-calm-systems",
    "/books",
    "/tools",
    "/bookmarks",
    "/photos",
    "/newsletter",
    "/rss.xml",
  ];

  // 1. Read-only concurrent load (200 requests, concurrency=10) with 25ms time-based RSS sampler
  const readSampler = startRssSampler(25);
  const readLatencies = [];
  let readErrors = 0;
  let readCursor = 0;
  await Promise.all(
    Array.from({ length: 10 }, async () => {
      while (readCursor < 200) {
        const idx = readCursor++;
        const route = readRoutes[idx % readRoutes.length];
        const t0 = performance.now();
        try {
          const res = await fetch(`${BASE_URL}${route}`);
          if (!res.ok) throw new Error(`${route} -> ${res.status}`);
          await res.arrayBuffer();
        } catch (err) {
          readErrors += 1;
          console.error(`Read failed (${route}):`, err.message);
        }
        readLatencies.push(performance.now() - t0);
      }
    }),
  );
  const readMem = readSampler.stop();

  // 2. Authenticate admin, create benchmark post & suggestion, prepare realistic multi-megapixel uploads
  const loginRes = await fetch(`${BASE_URL}/admin/login`, {
    method: "POST",
    redirect: "manual",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: "username=bench&password=bench-password-123",
  });
  const cookie = (loginRes.headers.get("set-cookie") || "").split(";")[0];
  if (!cookie.startsWith("admin_session=")) {
    throw new Error("Admin login failed in benchmark");
  }
  const dashHtml = await (await fetch(`${BASE_URL}/admin`, { headers: { cookie } })).text();
  const csrf = extractValue(dashHtml, "csrf_token");

  const createRes = await fetch(`${BASE_URL}/admin/posts/new`, {
    method: "POST",
    redirect: "manual",
    headers: { cookie, "content-type": "application/x-www-form-urlencoded" },
    body: `csrf_token=${csrf}&title=Benchmark+Post&slug=benchmark-post&status=published&body_text=Benchmark+persisted+content.`,
  });
  const editPath = createRes.headers.get("location");
  if (!editPath || !editPath.startsWith("/admin/posts/")) {
    throw new Error(`Unexpected create location: ${editPath}`);
  }

  const sugRes = await fetch(`${BASE_URL}/api/sendSuggestion`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ title: "Bench Book", author: "Bench Author" }),
  });
  if (!sugRes.ok) throw new Error(`sendSuggestion failed: ${sugRes.status}`);

  // Generate 6 distinct realistic images (1600x1066 ~0.8-1.2 MiB each with tEXt metadata forcing full decode+re-encode)
  const uploadImages = Array.from({ length: 6 }, (_, i) =>
    generateRealisticPng(1600, 1066, i + 1),
  );
  const avgUploadKiB = Math.round(
    uploadImages.reduce((s, b) => s + b.length, 0) / uploadImages.length / 1024,
  );

  // 3. Mixed load: run 6 realistic image uploads (concurrency=3 hitting MEDIA_MAX_CONCURRENT=2)
  //    concurrently with continuous reader traffic (concurrency=6), reporting latencies SEPARATELY!
  const mixedSampler = startRssSampler(25);
  const uploadLatencies = [];
  let uploadErrors = 0;
  const readerDuringUploadLatencies = [];
  let readerDuringUploadErrors = 0;
  let uploadsDone = false;

  const uploadRunner = (async () => {
    let idx = 0;
    await Promise.all(
      Array.from({ length: 3 }, async () => {
        while (idx < uploadImages.length) {
          const i = idx++;
          const t0 = performance.now();
          try {
            const form = new FormData();
            form.append("csrf_token", csrf);
            form.append(
              "cover",
              new Blob([uploadImages[i]], { type: "image/png" }),
              `photo-${i + 1}.png`,
            );
            const res = await fetch(`${BASE_URL}${editPath}/cover`, {
              method: "POST",
              headers: { cookie },
              body: form,
            });
            if (!res.ok) throw new Error(`cover upload ${i + 1} -> ${res.status}`);
            await res.text();
          } catch (err) {
            uploadErrors += 1;
            console.error(`Upload ${i + 1} failed:`, err.message);
          }
          uploadLatencies.push(performance.now() - t0);
        }
      }),
    );
    uploadsDone = true;
  })();

  const readerRunner = (async () => {
    let r = 0;
    await Promise.all(
      Array.from({ length: 6 }, async () => {
        while (!uploadsDone || r < 60) {
          if (uploadsDone && r >= 60) break;
          const cur = r++;
          const route = readRoutes[cur % readRoutes.length];
          const t0 = performance.now();
          try {
            const res = await fetch(`${BASE_URL}${route}`);
            if (!res.ok) throw new Error(`${route} -> ${res.status}`);
            await res.arrayBuffer();
          } catch (err) {
            readerDuringUploadErrors += 1;
            console.error(`Reader during upload failed (${route}):`, err.message);
          }
          readerDuringUploadLatencies.push(performance.now() - t0);
        }
      }),
    );
  })();

  await Promise.all([uploadRunner, readerRunner]);
  const mixedMem = mixedSampler.stop();

  console.log(
    JSON.stringify(
      {
        idleRssMiB: toMiB(idle.rssKb),
        readOnly: {
          ...summarizeLatencies(readLatencies, readErrors),
          ...readMem,
        },
        mixedLoad: {
          uploadFixture: {
            dimensions: "1600x1066",
            distinctImages: uploadImages.length,
            avgPayloadKiB: avgUploadKiB,
            note: "Each PNG carries tEXt metadata to force full decode + metadata strip + re-encode",
          },
          readsDuringUpload: summarizeLatencies(
            readerDuringUploadLatencies,
            readerDuringUploadErrors,
          ),
          imageUploads: summarizeLatencies(uploadLatencies, uploadErrors),
          memory: mixedMem,
        },
      },
      null,
      2,
    ),
  );
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
