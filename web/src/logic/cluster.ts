// BOOTH's `cluster`: every connected machine's readings as one.
//
// The port of `crates/butai-client/src/chrome/cluster.rs`, and the two have to
// add up to the same numbers. **Sums, not an average of percentages**:
// averaging four machines' CPU gives a number that is true of nothing. CPU is
// weighted by threads, RAM, disks and GPU memory are gigabytes out of gigabytes,
// GPU utilisation is the mean over *cards*, and traffic is a plain sum.
//
// The result is a `SysDto`, as though the cluster were one machine, so its worst
// reading and its colours come from the code every machine's do.

import type { DiskDto, GpuDto, NetDto, SysDto } from "../protocol/generated/protocol.ts";
import { machineIsDown, type MachineRow } from "./fleet.ts";

/// One of the cluster's gauges, and what the machine list can be switched to.
export type Reading = "CPU" | "RAM" | "GPU" | "NET" | "DSK";

export interface Cluster {
  sys: SysDto;
  agents: number;
  /// Machines in the sums. One that is away, or has sent no telemetry yet, is
  /// left out whole: its past as well, or the traces would show a cliff where
  /// nothing but the link went.
  counted: number;
  machines: number;
}

type Up = MachineRow & { sys: SysDto };

function answering(machines: readonly MachineRow[]): Up[] {
  return machines.filter((m): m is Up => !machineIsDown(m) && !!m.sys && m.sys.ram_total_gb > 0);
}

const sum = <T>(list: readonly T[], f: (t: T) => number) => list.reduce((n, t) => n + f(t), 0);
const threadsOf = (sys: SysDto) => sys.cpu_threads ?? sys.cpu_cores ?? null;

/// Add up the connected machines. `null` with fewer than two of them, where the
/// block would be the row under it written twice.
export function clusterOf(machines: readonly MachineRow[]): Cluster | null {
  if (machines.length < 2) return null;
  const up = answering(machines);

  // A platform that does not publish its thread count still has a CPU. It weighs
  // what the others do on average, and the total is then not printed.
  const known = up.map((m) => threadsOf(m.sys)).filter((t): t is number => t != null);
  const typical = known.length ? sum(known, (t) => t) / known.length : 1;
  const weight = (m: Up) => threadsOf(m.sys) ?? typical;
  const threads = sum(up, weight);

  const cards = up.flatMap((m) => m.sys.gpus || []);
  const nets = up.map((m) => machineNet(m.sys)).filter((n): n is NetDto => n != null);
  const gpu: GpuDto = {
    pct: cards.length ? sum(cards, (g) => g.pct) / cards.length : 0,
    mem_used_gb: sum(cards, (g) => g.mem_used_gb),
    mem_total_gb: sum(cards, (g) => g.mem_total_gb),
    hist: blend(cards.map((g) => [g.hist, 1]), true),
    name: `${cards.length} card${cards.length === 1 ? "" : "s"}`,
    temp_c: null,
    power_w: null,
  };
  const net: NetDto = {
    name: "",
    rx_bps: sum(nets, (n) => n.rx_bps),
    tx_bps: sum(nets, (n) => n.tx_bps),
    rx_hist: blend(nets.map((n) => [n.rx_hist, 1]), false),
    tx_hist: blend(nets.map((n) => [n.tx_hist, 1]), false),
    kind: "other",
    carrier: true,
    default_route: true,
    speed_mbps: null,
    driver: null,
  };
  const own = up.map((m) => machineDisk(m.sys)).filter((d): d is Capacity => d != null);
  const disk: DiskDto = {
    mount: "",
    source: "",
    fstype: "",
    kind: "local",
    used_gb: sum(own, (d) => d.used),
    total_gb: sum(own, (d) => d.total),
    stale: false,
  };
  const sys: SysDto = {
    cpu_pct: threads ? sum(up, (m) => m.sys.cpu_pct * weight(m)) / threads : 0,
    cpu_temp: null,
    cpu_hist: blend(up.map((m) => [m.sys.cpu_hist, weight(m)]), true),
    cpu_model: null,
    cpu_cores: null,
    cpu_threads: up.length && known.length === up.length ? threads : null,
    ram_used_gb: sum(up, (m) => m.sys.ram_used_gb),
    ram_total_gb: sum(up, (m) => m.sys.ram_total_gb),
    // Percentages on the wire, so they are weighted by what they are of.
    ram_hist: blend(up.map((m) => [m.sys.ram_hist, m.sys.ram_total_gb]), true),
    swap_used_gb: 0,
    swap_total_gb: 0,
    gpus: cards.length ? [gpu] : [],
    net: nets.length ? [net] : [],
    disks: own.length ? [disk] : [],
    containers: [],
    stacks: [],
  };
  return {
    sys,
    agents: sum(machines.filter((m) => !machineIsDown(m)), (m) => m.agents),
    counted: up.length,
    machines: machines.length,
  };
}

/// The one link a machine is counted by: its default route, or failing that its
/// busiest. Never all of them: a VPN's bytes cross the real link too, and would
/// be counted twice. The port of `net_ifaces` under `net = "auto"`.
export function machineNet(sys: SysDto): NetDto | null {
  const plumbing = ["loopback", "bridge", "veth"];
  const busy = (n: NetDto) => n.rx_bps + n.tx_bps;
  const links = (sys.net || []).filter((n) => n.carrier && !plumbing.includes(n.kind));
  links.sort((a, b) => Number(b.default_route) - Number(a.default_route) || busy(b) - busy(a));
  return links[0] ?? null;
}

export interface Capacity { used: number; total: number }

/// All of a machine's own disks, or `null` where it reports none. Only its own:
/// a share would be counted again by each machine that mounts it, and by the one
/// it lives on.
///
/// The daemon lists a device once. What it cannot fold is a ZFS pool, whose
/// datasets each report the whole pool's free space, so that is added once.
export function machineDisk(sys: SysDto): Capacity | null {
  let used = 0, free = 0;
  const pools = new Map<string, number>();
  for (const d of (sys.disks || []).filter((d) => d.kind === "local")) {
    const avail = Math.max(0, d.total_gb - d.used_gb);
    used += d.used_gb;
    if (d.fstype !== "zfs") { free += avail; continue; }
    const pool = d.source.split("/")[0]!;
    pools.set(pool, Math.max(pools.get(pool) ?? 0, avail));
  }
  const total = used + free + sum([...pools.values()], (avail) => avail);
  return total > 0 ? { used, total } : null;
}

/// Several histories as one, lined up on their newest samples: weighted, and
/// divided by the weights when `mean`. A shorter one is continued backwards at
/// its first sample, which is how a single trace pads itself.
export function blend(
  series: readonly (readonly [readonly number[] | null | undefined, number])[],
  mean: boolean,
): number[] {
  const use = series.flatMap(([s, w]) => (s && s.length && w > 0 ? [{ s, w }] : []));
  const len = Math.max(0, ...use.map(({ s }) => s.length));
  const over = mean ? sum(use, ({ w }) => w) : 1;
  return Array.from(
    { length: len },
    (_, i) => sum(use, ({ s, w }) => (s[Math.max(0, i + s.length - len)] ?? 0) * w) / over,
  );
}

/// One machine's part of a reading, for the split a gauge shows under the pointer.
export interface Part {
  label: string;
  /// Of what is in use across the cluster, 0..1. Not of this machine's own total.
  share: number;
  used: number;
  /// Absent for traffic, which has no full scale.
  total: number | null;
  net: NetDto | null;
}

/// Who a reading is made of, largest first. For a GPU this is its memory: that
/// is the half of it that adds up. A machine without the thing is not listed.
export function clusterSplit(machines: readonly MachineRow[], r: Reading): Part[] {
  const parts = answering(machines).flatMap((m): Omit<Part, "share">[] => {
    const { label, sys } = m;
    if (r === "CPU") {
      const total = threadsOf(sys);
      return [{ label, used: (sys.cpu_pct * (total ?? 1)) / 100, total, net: null }];
    }
    if (r === "RAM") return [{ label, used: sys.ram_used_gb, total: sys.ram_total_gb, net: null }];
    if (r === "DSK") {
      const disk = machineDisk(sys);
      return disk ? [{ label, ...disk, net: null }] : [];
    }
    if (r === "GPU") {
      const gpus = sys.gpus || [];
      if (!gpus.length) return [];
      const used = sum(gpus, (g) => g.mem_used_gb);
      return [{ label, used, total: sum(gpus, (g) => g.mem_total_gb), net: null }];
    }
    const net = machineNet(sys);
    return net ? [{ label, used: net.rx_bps + net.tx_bps, total: null, net }] : [];
  });
  const all = sum(parts, (p) => p.used);
  return parts.map((p) => ({ ...p, share: all ? p.used / all : 0 })).sort((a, b) => b.used - a.used);
}

/// `4 machines`, or `3 of 4 machines` while one of them is not in the sums.
export function countLabel(c: Cluster): string {
  return c.counted === c.machines ? `${c.machines} machines` : `${c.counted} of ${c.machines} machines`;
}
