// BOOTH's cluster block: what every machine adds up to.
//
// The fleet and every expected number are the ones in
// `crates/butai-client/src/chrome/cluster.rs`. The point of writing them down
// twice is that the two clients agree.

import { describe, expect, test } from "bun:test";

import { blend, clusterOf, clusterSplit, countLabel, machineDisk, machineNet, type Reading } from "../src/logic/cluster.ts";
import { machinePressure, type MachineRow } from "../src/logic/fleet.ts";
import { clusterGauges, machineReading } from "../src/pages/parts.ts";
import type { DiskDto, DiskKind, GpuDto, NetDto, NetKind, SysDto } from "../src/protocol/generated/protocol.ts";

const gpu = (pct: number, mem_used_gb: number, mem_total_gb: number): GpuDto => ({
  pct, mem_used_gb, mem_total_gb, hist: [pct, pct], name: "RTX 4090", temp_c: null, power_w: null,
});
const net = (name: string, kind: NetKind, default_route: boolean, rx: number, tx: number): NetDto => ({
  name, kind, default_route, rx_bps: rx, tx_bps: tx, rx_hist: [rx, rx], tx_hist: [tx, tx],
  carrier: true, speed_mbps: null, driver: null,
});
const disk = (source: string, kind: DiskKind, used_gb: number, total_gb: number): DiskDto => ({
  mount: `/mnt/${source}`, source, fstype: source.startsWith("/dev/") ? "ext4" : "zfs", kind, used_gb, total_gb, stale: false,
});
const sys = (threads: number | null, cpu: number, used: number, total: number, gpus: GpuDto[] = []): SysDto => ({
  cpu_pct: cpu, cpu_temp: null, cpu_hist: [cpu, cpu], cpu_model: null, cpu_cores: null, cpu_threads: threads,
  ram_used_gb: used, ram_total_gb: total, ram_hist: [(used / total) * 100, (used / total) * 100],
  swap_used_gb: 0, swap_total_gb: 0, gpus, net: [net("eth0", "wired", true, 1e6, 2e5)],
  disks: [disk("/dev/sda1", "local", 300, 900)], containers: [], stacks: [],
});
const row = (label: string, agents: number, s: SysDto | null, error: string | null = null): MachineRow =>
  ({ daemon: label, label, sys: s, error, agents });
const fleet = () => [
  row("local", 6, sys(16, 34, 33, 79, [gpu(8, 2, 12)])),
  row("build-01", 2, sys(32, 71, 41, 126)),
  row("gpu-box", 2, sys(24, 22, 58, 126, [gpu(97, 22, 24), gpu(88, 20, 24)])),
  row("mini", 1, sys(10, 12, 7, 16)),
];

describe("the cluster", () => {
  test("is sums, and not an average of percentages", () => {
    const c = clusterOf(fleet())!;
    expect(c.sys.cpu_pct).toBeCloseTo(42.24, 1);
    expect(c.sys.cpu_hist.at(-1)).toBeCloseTo(42.24, 1);
    expect(c.sys.cpu_threads).toBe(82);
    expect([c.agents, c.counted, c.machines]).toEqual([11, 4, 4]);
    expect(clusterGauges(c).map((g) => [g.label, g.text])).toEqual([
      ["cpu 82T", "42%"],
      ["ram", "40% 139/347G"],
      ["gpu 3 cards", "64% 44/60G"],
      ["net", "↓4.0M ↑800k"],
      ["dsk", "33% 1.2/3.5T"],
    ]);
    // Folded, it names its worst like any machine: the cards' memory.
    expect(machinePressure(c.sys)).toEqual({ label: "GPU", pct: (44 / 60) * 100 });
  });

  test("is nothing with one machine, and has no gauges with none answering", () => {
    expect(clusterOf(fleet().slice(0, 1))).toBeNull();
    const gone = clusterOf(fleet().map((m) => ({ ...m, error: "no route" })))!;
    expect([gone.counted, gone.sys.cpu_pct, clusterGauges(gone).length]).toEqual([0, 0, 0]);
  });

  test("leaves a machine that is away out of the sums and the traces", () => {
    const list = fleet();
    list[1] = { ...list[1]!, error: "no route" };
    const c = clusterOf(list)!;
    expect(c.sys.ram_total_gb).toBe(221);
    expect(c.sys.cpu_hist[0]).toBeCloseTo(c.sys.cpu_pct, 5);
    expect([c.agents, countLabel(c)]).toEqual([9, "3 of 4 machines"]);
    // Connected, but nothing measured yet.
    list[1] = row("build-01", 0, null);
    expect(clusterOf(list)!.counted).toBe(3);
  });

  test("weighs a machine with no thread count as the others, and prints no total", () => {
    const list = fleet();
    list[3] = row("mini", 1, sys(null, 12, 7, 16));
    const c = clusterOf(list)!;
    expect(c.sys.cpu_pct).toBeCloseTo((544 + 2272 + 528 + 288) / 96, 5);
    expect(clusterGauges(c)[0]!.label).toBe("cpu");
  });

  test("counts a machine by one link, so a tunnel's bytes are not counted twice", () => {
    const s = sys(8, 1, 1, 8);
    s.net = [net("lo", "loopback", false, 9e9, 9e9), net("wg0", "vpn", false, 7e6, 0), net("eth0", "wired", true, 6e6, 1)];
    expect(machineNet(s)!.name).toBe("eth0");
    expect(machineNet({ ...s, net: s.net.slice(0, 2) })!.name).toBe("wg0");
    expect(machineNet({ ...s, net: [] })).toBeNull();
  });

  test("has every disk a machine has, each once, and no one else's", () => {
    const list = fleet();
    const [local, build, box] = list.map((m) => m.sys!) as [SysDto, SysDto, SysDto];
    local.disks = [
      disk("/dev/nvme0n1p2", "local", 100, 900), disk("/dev/sdb1", "local", 500, 3600),
      disk("/dev/nas", "network", 9000, 9900), disk("/dev/loop3", "layer", 1, 1), disk("/dev/shm", "memory", 1, 40),
    ];
    expect(machineDisk(local)).toEqual({ used: 600, total: 4500 });
    // Two datasets of one pool with 700 free, and a pool of its own.
    build.disks = [disk("tank/home", "local", 200, 900), disk("tank/vm", "local", 100, 800), disk("fast", "local", 50, 100)];
    expect(machineDisk(build)).toEqual({ used: 350, total: 1100 });
    box.disks = [];
    expect(machineDisk(box)).toBeNull();
    const c = clusterOf(list)!;
    expect(c.sys.disks.map((d) => [d.used_gb, d.total_gb])).toEqual([[1250, 6500]]);
    expect(clusterSplit(list, "DSK").map((p) => p.label)).toEqual(["local", "build-01", "mini"]);
    expect(machineReading(box, "DSK")).toEqual({ text: "no disk", pct: null });
    // Folded, the disks are the worst only once they are nearly full.
    expect(machinePressure(c.sys).label).toBe("GPU");
    for (const m of list) m.sys!.disks = [disk("/dev/sda1", "local", 97, 100)];
    expect(machinePressure(clusterOf(list)!.sys)).toEqual({ label: "DSK", pct: 97 });
    for (const m of list) m.sys!.disks = [];
    expect(clusterGauges(clusterOf(list)!).map((g) => g.reading)).toEqual(["CPU", "RAM", "GPU", "NET"]);
  });

  test("lines histories up on their newest sample", () => {
    expect(blend([[[1, 2, 3, 4], 1], [[10, 20], 1]], false)).toEqual([11, 12, 13, 24]);
    expect(blend([[[1, 2, 3, 4], 1], [[10, 20], 1]], true)).toEqual([5.5, 6, 6.5, 12]);
    expect(blend([[[], 1], [null, 1]], true)).toEqual([]);
  });
});

describe("one reading", () => {
  test("is what every machine shows once it is picked", () => {
    const show = (r: Reading) => fleet().map((m) => machineReading(m.sys!, r).text);
    expect(show("CPU")).toEqual(["34% 16T", "71% 32T", "22% 24T", "12% 10T"]);
    expect(show("RAM")).toEqual(["33/79G", "41/126G", "58/126G", "7/16G"]);
    expect(show("GPU")).toEqual(["8% 2/12G", "no gpu", "97% 42/48G", "no gpu"]);
    expect(show("NET")).toEqual(Array(4).fill("↓1.0M ↑200k"));
    expect(show("DSK")).toEqual(Array(4).fill("300/900G"));
    // No GPU is not a GPU at 0%.
    expect(machineReading(fleet()[1]!.sys!, "GPU").pct).toBeNull();
  });

  test("splits by who is using it, largest first", () => {
    const cpu = clusterSplit(fleet(), "CPU");
    expect(cpu.map((p) => [p.label, +p.used.toFixed(1), p.total])).toEqual([
      ["build-01", 22.7, 32], ["local", 5.4, 16], ["gpu-box", 5.3, 24], ["mini", 1.2, 10],
    ]);
    expect(cpu.reduce((n, p) => n + p.share, 0)).toBeCloseTo(1, 5);
    expect(clusterSplit(fleet(), "GPU").map((p) => p.label)).toEqual(["gpu-box", "local"]);
  });
});
