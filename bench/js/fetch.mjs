// Control: Bun's built-in fetch (Zig HTTP client + BoringSSL), same scenarios and
// `metric value` protocol as the Rust children. Usage: bun fetch.mjs <scenario> <base>.
const [scenario0 = "", base = ""] = process.argv.slice(2);
const scenario = scenario0.replace(/^tls_/, "");
const scale = Number(process.env.BENCH_SCALE ?? 1);
const n = (b) => Math.max(1, Math.floor(b * scale));
const opts = { tls: { rejectUnauthorized: false } };
const report = (k, v) => console.log(`${k} ${v}`);

async function get(url, headers) {
  const res = await fetch(url, { ...opts, headers });
  if (!res.ok) throw new Error(`status ${res.status}`);
  let len = 0;
  for await (const chunk of res.body) len += chunk.length;
  return len;
}

function probe() {
  const [t, cpu] = [performance.now(), process.cpuUsage()];
  return (ops) => {
    const wall = performance.now() - t;
    const c = process.cpuUsage(cpu);
    const cpuMs = (c.user + c.system) / 1e3;
    report("wall_ms", wall);
    report("cpu_ms", cpuMs);
    report("ops_s", ops / (wall / 1e3));
    report("cpu_ns_op", (cpuMs * 1e6) / ops);
    report("rss_kb", process.memoryUsage().rss / 1024);
    report("peak_rss_kb", process.resourceUsage().maxRSS);
  };
}

function percentiles(name, xs) {
  xs.sort((a, b) => a - b);
  const at = (p) => xs[Math.floor((xs.length - 1) * p)];
  report(`p50_${name}`, at(0.5));
  report(`p99_${name}`, at(0.99));
}

async function sequential(count, headers) {
  const url = `${base}/small`;
  await get(url, headers);
  const lat = [];
  const done = probe();
  for (let i = 0; i < count; i++) {
    const t = performance.now();
    await get(url, headers);
    lat.push(Math.round((performance.now() - t) * 1e3));
  }
  done(count);
  percentiles("lat_us", lat);
}

switch (scenario) {
  case "noop":
    break;
  case "cold":
    if ((await get(`${base}/small`)) !== 13) throw new Error("short body");
    report("main_ms", performance.now());
    break;
  case "seq":
    await sequential(n(10_000));
    break;
  case "handshake":
    await sequential(n(200), { connection: "close" });
    break;
  case "conc": {
    const per = Math.floor(n(20_000) / 64);
    const done = probe();
    await Promise.all(
      Array.from({ length: 64 }, async () => {
        for (let i = 0; i < per; i++) await get(`${base}/small`);
      }),
    );
    done(per * 64);
    break;
  }
  case "big": {
    const count = n(10);
    const [t, done] = [performance.now(), probe()];
    let bytes = 0;
    for (let i = 0; i < count; i++) bytes += await get(`${base}/big`);
    if (bytes !== count * 10 * 1024 * 1024) throw new Error("short body");
    report("mb_s", bytes / 1e6 / ((performance.now() - t) / 1e3));
    done(count);
    break;
  }
  default:
    console.error(`unsupported scenario ${scenario0}`);
    process.exit(2);
}
