// The `agent` scenarios (see src/agent.rs) for JS runtimes: Bun fetch (Zig HTTP +
// BoringSSL) and Node fetch (undici + OpenSSL). Same `metric value` / `sync` / `sample`
// protocol as the Rust children. Usage: <bun|node> agent.mjs <agent|agent_soak> <base>.
// Node skips certificate checks via NODE_TLS_REJECT_UNAUTHORIZED=0 (set by the driver).
const [scenario = "", base = "", , factor = "1", idle = "20", soakArg = "1000"] = process.argv.slice(2);
const isBun = typeof Bun !== "undefined";
const TTFT_MS = 200, GAP_MS = 15, BODY_LEN = 100 * 1024;
const EVENTS = Math.max(1, Math.floor(1000 * Number(factor)));
const TOOLS = 6, TOOL_DELAY_MS = 50, WS_ROUNDS = 10;
const IDLE_MS = Number(idle) * 1000;
const SOAK_TURNS = Number(soakArg);
const opts = isBun ? { tls: { rejectUnauthorized: false } } : {};
const report = (k, v) => console.log(`${k} ${v}`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// Epoch µs on the monotonic clock, anchored at a Date.now() tick (performance.timeOrigin
// can be milliseconds off the system clock the server stamps with).
const epochOffsetUs = (() => {
  const d0 = Date.now();
  let d;
  while ((d = Date.now()) === d0);
  return d * 1000 - performance.now() * 1000;
})();
const epochUs = () => performance.now() * 1000 + epochOffsetUs;
const t0 = performance.now();

const acknowledgments = (await import("node:readline")).createInterface({ input: process.stdin })[Symbol.asyncIterator]();
async function mark(name) {
  console.log(`sync ${name}`);
  if ((await acknowledgments.next()).done) throw new Error("runner closed stdin");
}
const sample = (name) => console.log(`sample ${name}`);

const body = (() => {
  const line = 'fn main() { println!(\\"hello, world\\"); } // context line of a source file\\n';
  let s = '{"model":"bench-1","stream":true,"max_tokens":4096,"messages":[';
  for (let i = 0; s.length < BODY_LEN - 200; i++) {
    s += `{"role":"${i % 2 ? "assistant" : "user"}","content":"${line.repeat(16)}"},`;
  }
  return new TextEncoder().encode(s + '{"role":"user","content":"continue"}]}');
})();

const streamUrl = (ttft, n, gap) => `${base}/agent/stream?ttft=${ttft}&n=${n}&gap=${gap}`;
const wsUrl = base.replace(/^https/, "wss") + "/ws";

class Turn {
  constructor(cold = false) {
    this.start = performance.now();
    this.first = null;
    this.lags = [];
    this.events = 0;
    this.done = false;
    this.cold = cold;
  }
  onEvent(data) {
    if (data === "[DONE]") {
      this.done = true;
      return;
    }
    const now = epochUs();
    if (this.first === null) {
      this.first = performance.now() - this.start;
      if (this.cold) {
        report("cold_epoch_us", now);
        sample("first");
      }
    }
    this.events++;
    const m = /"ts":(\d+)/.exec(data);
    if (m) this.lags.push(now - Number(m[1]));
  }
  check(n) {
    if (this.events !== n || !this.done || this.lags.length !== n)
      throw new Error(`short stream: ${this.events} events, done ${this.done}`);
    return this;
  }
  report(p, ttft) {
    if (this.first !== null) report(`${p}_added_ms`, this.first - ttft);
    const xs = [...this.lags].sort((a, b) => a - b);
    const at = (q) => xs[Math.floor((xs.length - 1) * q)];
    report(`${p}_lag_p50_us`, at(0.5));
    report(`${p}_lag_p99_us`, at(0.99));
    report(`${p}_lag_max_us`, at(1));
    report(`${p}_jit_p50_us`, at(0.5) - xs[0]);
    report(`${p}_jit_p99_us`, at(0.99) - xs[0]);
    report(`${p}_wall_ms`, performance.now() - this.start);
  }
}

async function turn(url, n, t = new Turn()) {
  const res = await fetch(url, {
    ...opts,
    method: "POST",
    headers: { "content-type": "application/json", accept: "text/event-stream" },
    body,
  });
  if (!res.ok) throw new Error(`status ${res.status}`);
  const dec = new TextDecoder();
  let buf = "";
  for await (const chunk of res.body) {
    buf += dec.decode(chunk, { stream: true });
    let i;
    while ((i = buf.indexOf("\n\n")) >= 0) {
      const ev = buf.slice(0, i);
      buf = buf.slice(i + 2);
      const data = ev
        .split("\n")
        .filter((l) => l.startsWith("data:"))
        .map((l) => l.slice(l[5] === " " ? 6 : 5))
        .join("\n");
      if (data) t.onEvent(data);
    }
  }
  return t.check(n);
}

async function tools(k) {
  return Promise.all(
    Array.from({ length: k }, async () => {
      const t = performance.now();
      const res = await fetch(`${base}/agent/tool?delay=${TOOL_DELAY_MS}`, opts);
      const len = (await res.arrayBuffer()).byteLength;
      if (len < 1024) throw new Error(`short tool body ${len}`);
      return Math.max(0, performance.now() - t - TOOL_DELAY_MS);
    }),
  );
}

async function wsCycle() {
  if (typeof WebSocket === "undefined") return null;
  const ws = isBun
    ? new WebSocket(wsUrl, { tls: { rejectUnauthorized: false } })
    : new WebSocket(wsUrl);
  ws.binaryType = "arraybuffer";
  const queue = [];
  let waiter = null;
  ws.onmessage = (e) => (waiter ? (waiter(e.data), (waiter = null)) : queue.push(e.data));
  await new Promise((res, rej) => {
    ws.onopen = res;
    ws.onerror = () => rej(new Error("ws error"));
  });
  const msg = new TextEncoder().encode("0123456789abcdef0123456789abcdef");
  for (let i = 0; i < WS_ROUNDS; i++) {
    ws.send(msg);
    const got = queue.length ? queue.shift() : await new Promise((r) => (waiter = r));
    if (got.byteLength !== msg.length) throw new Error("bad echo");
  }
  await new Promise((res) => {
    ws.onclose = res;
    ws.close(1000);
  });
  return true;
}

async function session() {
  const paced = streamUrl(TTFT_MS, EVENTS, GAP_MS);
  const cold = await turn(streamUrl(0, EVENTS, GAP_MS), EVENTS, new Turn(true));
  report("cold_main_ms", cold.start - t0 + cold.first);
  await mark("cold");
  await mark("turn_start");
  const t = await turn(paced, EVENTS);
  await mark("turn_end");
  t.report("turn", TTFT_MS);
  await mark("warm_start");
  let added = 0;
  for (let i = 0; i < 2; i++) added += (await turn(paced, EVENTS)).first - TTFT_MS;
  await mark("warm_end");
  report("warm_added_ms", added / 2);
  await mark("idle_start");
  await sleep(IDLE_MS);
  await mark("idle_end");
  await mark("mixed_start");
  const [mt, gets] = await Promise.all([turn(paced, EVENTS), sleep(500).then(() => tools(TOOLS))]);
  await mark("mixed_end");
  mt.report("mixed", TTFT_MS);
  gets.sort((a, b) => a - b);
  report("tool_p50_ms", gets[Math.floor(gets.length / 2)]);
  report("tool_max_ms", gets[gets.length - 1]);
  await mark("stale");
  try {
    const st = await turn(paced, EVENTS);
    report("stale_ok", 1);
    st.report("stale", TTFT_MS);
  } catch (e) {
    report("stale_ok", 0);
    console.error(`stale turn failed: ${e}`);
    (await turn(paced, EVENTS)).report("stale_retry", TTFT_MS);
  }
  await mark("end");
}

async function soak() {
  const N = 200;
  const url = streamUrl(0, N, 0);
  let fails = 0, wsOk = 0;
  const t = performance.now();
  sample("soak_0");
  for (let i = 1; i <= SOAK_TURNS; i++) {
    try {
      await turn(url, N);
    } catch (e) {
      fails++;
      console.error(`soak turn ${i}: ${e}`);
    }
    if (i % 25 === 0) await tools(4).catch(() => fails++);
    if (i % 40 === 0) {
      try {
        if (await wsCycle()) wsOk++;
      } catch (e) {
        fails++;
        console.error(`soak ws ${i}: ${e}`);
      }
    }
    if (i % 50 === 0) await mark("stale");
    if (i % 100 === 0) await sleep(2000);
    if (i % 10 === 0) sample(`soak_${i}`);
  }
  report("soak_fail", fails);
  report("soak_ws", wsOk);
  report("soak_wall_s", (performance.now() - t) / 1000);
}

switch (scenario) {
  case "noop":
    break;
  case "agent":
    await session();
    break;
  case "agent_soak":
    await soak();
    break;
  default:
    console.error(`unsupported scenario ${scenario}`);
    process.exit(2);
}
// Exit with the pool still open (Node / Bun would otherwise wait for keep-alive sockets).
process.exit(0);

process.stdin.destroy();
