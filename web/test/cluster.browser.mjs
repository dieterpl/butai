// Run: bun test/cluster.browser.mjs [folder for screenshots]
// BOOTH's cluster block in a real browser, on the fleet `cluster.test.ts` uses.
import { chromium } from "playwright";
import { spawn } from "node:child_process";
import assert from "node:assert/strict";

const PORT = 5189, URL_ = `http://127.0.0.1:${PORT}`, shots = process.argv[2];
const server = spawn("bun", ["run", "dev", "--host", "127.0.0.1", "--port", String(PORT), "--strictPort"], { stdio: "ignore" });
let browser;
const errors = [];
const wave = (v, by) => Array.from({ length: 80 }, (_, i) => Math.max(0, v + by * Math.sin(i / 5)));
const gpu = (pct, mem_used_gb, mem_total_gb) => ({ pct, mem_used_gb, mem_total_gb, hist: wave(pct, 3), name: "RTX 4090", temp_c: null, power_w: null });
const system = (threads, cpu, used, total, rx, tx, disks, gpus = []) => ({
  cpu_pct: cpu, cpu_temp: 50, cpu_hist: wave(cpu, 9), cpu_model: "Test CPU", cpu_cores: threads / 2, cpu_threads: threads,
  ram_used_gb: used, ram_total_gb: total, ram_hist: wave((used / total) * 100, 1), swap_used_gb: 0, swap_total_gb: 0, gpus,
  net: [{ name: "eth0", kind: "wired", carrier: true, default_route: true, speed_mbps: 1000, driver: null, rx_bps: rx, tx_bps: tx, rx_hist: wave(rx, rx / 2), tx_hist: wave(tx, tx / 2) }],
  disks: disks.map(([u, t], i) => ({ mount: i ? `/data${i}` : "/", source: `/dev/sd${i}`, fstype: "ext4", kind: "local", used_gb: u, total_gb: t, stale: false })),
  containers: [], stacks: [],
});
const daemon = (key, sys) => ({ key, label: key, socket: `/${key}.sock`, primary: key === "local", source: "test", error: null, system: sys });
const fleet = [
  daemon("local", system(16, 34, 33, 79, 1.2e6, 2.1e5, [[412, 916], [2600, 3667]], [gpu(8, 2, 12)])),
  daemon("build-01", system(32, 71, 41, 126, 38e6, 2.4e6, [[1500, 1863]])),
  daemon("gpu-box", system(24, 22, 58, 126, 3.1e6, 6.4e5, [[610, 1863], [5200, 7452]], [gpu(97, 22, 24), gpu(88, 20, 24)])),
  daemon("mini", system(10, 12, 7, 16, 9e4, 3e4, [[180, 460]])),
];
const agent = (pane, title) => ({ pane, title, state: "idle", exited: null, question: false, started_ms: 0, unread: false });
const changes = { branch: "main", ahead: 0, behind: 0, upstream: null, state: "clean", conflicted: [], unstaged: [], staged: [], recent_commits: [] };
const space = (d, id, name, ...titles) => ({ id: `${d}:${id}`, daemon: d, name, cwd: `/test/${name}`, processes: [], changes, stage: null,
  agents: titles.map((t, i) => agent(`${d}:${id}${i}`, t)) });
const spaces = [space("local", 1, "butai", "claude", "codex"), space("build-01", 1, "ci", "claude"), space("gpu-box", 1, "diffusion", "claude")];

async function booth(daemons, viewport = { width: 1280, height: 800 }, context = null) {
  const page = await (context ?? browser).newPage(context ? undefined : { viewport });
  if (context) await page.setViewportSize(viewport);
  page.setDefaultTimeout(5000);
  page.on("pageerror", (e) => errors.push(e.message));
  await page.routeWebSocket("**/ws?*", () => {});
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === "/api/events") return route.fulfill({ status: 200, contentType: "text/event-stream", body: ": fixture\n\n" });
    let body = { ok: true };
    if (path === "/api/state") body = { daemons, workspaces: spaces, system: daemons[0].system };
    else if (path === "/api/daemons") body = { daemons };
    else if (path === "/api/agents") body = ["claude", "codex"];
    else if (/\/workspaces\/[^/]+$/.test(path)) body = spaces.find((w) => path.endsWith(w.id)) ?? spaces[0];
    return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
  });
  await page.goto(URL_);
  await page.getByRole("button", { name: /booth/i }).first().click();
  return page;
}
const shot = async (page, name) => { if (shots) await page.screenshot({ path: `${shots}/${name}.png` }); };

try {
  for (let i = 0; i < 100; i++) {
    try { if ((await fetch(URL_)).ok) break; } catch {}
    await new Promise((r) => setTimeout(r, 100));
  }
  browser = await chromium.launch();
  const context = await browser.newContext();
  const page = await booth(fleet, undefined, context);
  const gauge = (r) => page.locator(`[data-cluster-reading="${r}"]`);
  const machine = (name) => page.locator('[data-slot="row"]').filter({ hasText: new RegExp(`^\\s*>${name}`) });
  const says = async (r, want) => assert.match((await gauge(r).innerText()).replace(/\s+/g, " "), want);

  // Open, with every machine in it.
  await gauge("CPU").waitFor();
  await says("CPU", /cpu 82T 42%/);
  await says("RAM", /ram 40% 139\/347G/);
  await says("GPU", /gpu 3 cards 64% 44\/60G/);
  await says("NET", /net ↓42\.4M ↑3\.3M/);
  await says("DSK", /dsk 65% 10\.3\/15\.8T/);
  assert.equal(Math.round(await gauge("DSK").getByRole("progressbar").getAttribute("aria-valuenow")), 65);
  assert.match(await machine("gpu-box").innerText(), /GPU 97%/);
  await page.getByText("4 machines", { exact: true }).waitFor();
  await shot(page, "web-open");

  // Pointing at a gauge says who it is, largest first.
  await gauge("CPU").hover();
  const split = page.locator('[data-cluster-split="CPU"]').first();
  await split.waitFor();
  assert.match((await split.innerText()).replace(/\s+/g, " "), /build-01 22\.7\/32T local 5\.4\/16T gpu-box 5\.3\/24T mini 1\.2\/10T/);
  await shot(page, "web-hover");

  await page.mouse.move(5, 5, { steps: 5 }); // off the first one, as a hand would
  await gauge("DSK").hover();
  const disks = page.locator('[data-cluster-split="DSK"]').first();
  await disks.waitFor();
  assert.match((await disks.innerText()).replace(/\s+/g, " "), /gpu-box 5\.7\/9\.1T local 2\.9\/4\.5T build-01 1\.5\/1\.8T mini 180\/460G/);
  await shot(page, "web-disk-hover");
  await gauge("DSK").click();
  assert.match(await machine("build-01").innerText(), /1\.5\/1\.8T/);
  await shot(page, "web-disk");
  await gauge("DSK").click();

  // Pressing one switches the machines to it, and again switches them back.
  await gauge("GPU").click();
  assert.match(await machine("gpu-box").innerText(), /97% 42\/48G/);
  assert.match(await machine("mini").innerText(), /no gpu/);
  assert.equal(await machine("mini").getByRole("progressbar").count(), 0, "no GPU is not a GPU at 0%");
  await shot(page, "web-gpu");
  await gauge("GPU").click();
  assert.match(await machine("gpu-box").innerText(), /GPU 97%/);
  await gauge("NET").focus();
  await page.keyboard.press("Enter");
  assert.match(await machine("build-01").innerText(), /↓38\.0M ↑2\.4M/);
  await page.getByRole("button", { name: "net ✕" }).click();
  assert.match(await machine("build-01").innerText(), /CPU 71%/);

  // It folds to one row like a machine, and a reload leaves it folded.
  await page.locator('[data-slot="section-title"]').filter({ hasText: /^\s*v\s*cluster/ }).click();
  await machine("cluster").waitFor();
  assert.equal(await gauge("CPU").count(), 0);
  assert.match(await machine("cluster").innerText(), /GPU 73%/);
  await shot(page, "web-folded");
  await page.close();
  const again = await booth(fleet, undefined, context);
  const row = again.locator('[data-slot="row"]').filter({ hasText: /^\s*>cluster/ });
  await row.click();
  await again.locator('[data-cluster-reading="CPU"]').waitFor();
  await again.close();

  // A machine that went away is out of the sums, and the title says so.
  const away = await booth(fleet.map((d) => (d.key === "build-01" ? { ...d, error: "no route to host" } : d)));
  await away.getByText("3 of 4 machines", { exact: true }).waitFor();
  assert.match(await away.locator('[data-cluster-reading="CPU"]').innerText(), /50T/);
  await shot(away, "web-away");

  // One machine is not a cluster.
  const alone = await booth(fleet.slice(0, 1));
  await alone.locator('[data-slot="row"]').filter({ hasText: /^\s*>local/ }).waitFor();
  assert.equal(await alone.locator("[data-cluster-reading]").count(), 0);

  // A phone has no COMPUTE column, so it gets the one line.
  const phone = await booth(fleet, { width: 390, height: 800 });
  const line = phone.locator("[data-cluster-line]");
  await line.waitFor();
  assert.match((await line.innerText()).replace(/\s+/g, " "), /CPU 42% RAM 40% GPU 64% NET ↓42\.4M ↑3\.3M DSK 65%/);
  const box = () => line.evaluate((e) => [e.scrollWidth, e.clientWidth, e.clientHeight]);
  const [wide, room, height] = await box();
  assert.ok(wide <= room, `the line is cut off: ${wide} of ${room}`);
  await shot(phone, "web-phone");
  await phone.setViewportSize({ width: 340, height: 700 });
  const small = await box();
  assert.ok(small[0] <= small[1] && small[2] > height, `a second line, not a cut one: ${small}`);
  await shot(phone, "web-phone-small");

  assert.deepEqual(errors, []);
  console.log("cluster: ok");
} finally {
  await browser?.close();
  server.kill();
}
