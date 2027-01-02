//! BOOTH's `cluster` block: every connected machine's readings as one.
//!
//! **Sums, not an average of percentages.** [`MachineRow`] says why: averaging
//! four machines' CPU gives a number that is true of nothing. So each reading is
//! added up in its own unit and only then divided. CPU is weighted by threads,
//! RAM, disks and GPU memory are gigabytes out of gigabytes, GPU utilisation is
//! the mean over *cards*, and traffic is a plain sum.
//!
//! **The result is a [`SysDto`]**, as though the cluster were one machine. That
//! is what lets its summary row, its worst reading, its colours and its traces
//! come from the code every machine's do, instead of a second opinion on them.
//!
//! It is a block like a machine's, with the same `v`/`>` in front, and folds to
//! the same one line. Two things differ: it starts open, and its fold is
//! remembered. A press on one of its gauges picks that reading, and the machines
//! below then show it instead of each one's busiest.

use butai_protocol::api::{DiskDto, DiskKind, GpuDto, NetDto, NetKind, SysDto};
use ratatui::buffer::Buffer;
use ratatui::style::Color;

use super::{
    booth_compute_machine_at, braille_trace, cap_pair, draw_meter, draw_net_gauge,
    draw_section_sep, fill_row, fmt_rate, gauge_head, gauge_trace, load_role, net_ifaces, pct_of,
    put_str, BoothColumns, DiskRead, Fit, Head, LRect, MachineRead, MachineRow, Pen, Theme, View,
    COMPUTE_METER_MIN, DISK_GAUGE_H, GAUGE_H, NET_GAUGE_H,
};
use crate::config::{NetMode, NetSelect};

/// What the block is called, in the column a machine's name goes.
pub const CLUSTER_LABEL: &str = "cluster";

/// Machine rows the cluster block leaves room for. On a short terminal it gives
/// up its gauges first, and then itself, before the list gets shorter than this.
const MACHINES_KEPT: u16 = 4;

/// One of the cluster's gauges, and what the machine list can be switched to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    Cpu,
    Ram,
    Gpu,
    Net,
    Disk,
}

impl Reading {
    fn label(self) -> &'static str {
        match self {
            Reading::Cpu => "CPU",
            Reading::Ram => "RAM",
            Reading::Gpu => "GPU",
            Reading::Net => "NET",
            Reading::Disk => "DSK",
        }
    }
}

/// Every machine that is answering, added up.
#[derive(Debug, Clone)]
pub struct Cluster {
    pub sys: SysDto,
    pub agents: usize,
    /// Machines in the sums. One that is away, or has sent no telemetry yet, is
    /// left out of them whole: its past as well, or the traces would show a
    /// cliff where nothing but the link went.
    pub counted: usize,
    pub machines: usize,
}

/// Add up the connected machines. `None` with fewer than two of them, where the
/// block would be the row under it written twice.
pub fn cluster(machines: &[MachineRow<'_>]) -> Option<Cluster> {
    if machines.len() < 2 {
        return None;
    }
    let up: Vec<&MachineRow<'_>> =
        machines.iter().filter(|m| m.live && m.sys.ram_total_gb > 0.0).collect();
    let sum = |f: &dyn Fn(&SysDto) -> f32| up.iter().map(|m| f(m.sys)).sum::<f32>();

    // A platform that does not publish its thread count still has a CPU. It
    // weighs what the others do on average, and the total is then not printed.
    let threads: Vec<Option<u16>> =
        up.iter().map(|m| m.sys.cpu_threads.or(m.sys.cpu_cores)).collect();
    let known: Vec<f32> = threads.iter().flatten().map(|&t| f32::from(t)).collect();
    let typical =
        if known.is_empty() { 1.0 } else { known.iter().sum::<f32>() / known.len() as f32 };
    let weight = |i: usize| threads[i].map_or(typical, f32::from);
    let all_threads: f32 = (0..up.len()).map(weight).sum();
    let busy: f32 = up.iter().enumerate().map(|(i, m)| m.sys.cpu_pct * weight(i)).sum();

    let ram_total_gb = sum(&|s| s.ram_total_gb);
    let cards: Vec<&GpuDto> = up.iter().flat_map(|m| &m.sys.gpus).collect();
    let nets: Vec<&NetDto> = up.iter().filter_map(|m| machine_net(m.sys)).collect();
    let disk = up
        .iter()
        .filter_map(|m| machine_disk(m.sys))
        .reduce(|(used, total), (u, t)| (used + u, total + t));

    let sys = SysDto {
        cpu_pct: if all_threads > 0.0 { busy / all_threads } else { 0.0 },
        cpu_hist: blend(
            up.iter().enumerate().map(|(i, m)| (m.sys.cpu_hist.as_slice(), weight(i))),
            true,
        ),
        cpu_threads: (!up.is_empty() && known.len() == up.len())
            .then(|| all_threads.min(f32::from(u16::MAX)) as u16),
        ram_used_gb: sum(&|s| s.ram_used_gb),
        ram_total_gb,
        // Percentages on the wire, so they are weighted by what they are of.
        ram_hist: blend(up.iter().map(|m| (m.sys.ram_hist.as_slice(), m.sys.ram_total_gb)), true),
        gpus: if cards.is_empty() {
            Vec::new()
        } else {
            vec![GpuDto {
                pct: cards.iter().map(|g| g.pct).sum::<f32>() / cards.len() as f32,
                mem_used_gb: cards.iter().map(|g| g.mem_used_gb).sum(),
                mem_total_gb: cards.iter().map(|g| g.mem_total_gb).sum(),
                hist: blend(cards.iter().map(|g| (g.hist.as_slice(), 1.0)), true),
                name: format!("{} card{}", cards.len(), if cards.len() == 1 { "" } else { "s" }),
                temp_c: None,
                power_w: None,
            }]
        },
        net: if nets.is_empty() {
            Vec::new()
        } else {
            vec![NetDto {
                name: String::new(),
                rx_bps: nets.iter().map(|n| n.rx_bps).sum(),
                tx_bps: nets.iter().map(|n| n.tx_bps).sum(),
                rx_hist: blend(nets.iter().map(|n| (n.rx_hist.as_slice(), 1.0)), false),
                tx_hist: blend(nets.iter().map(|n| (n.tx_hist.as_slice(), 1.0)), false),
                kind: NetKind::Other,
                carrier: true,
                default_route: true,
                speed_mbps: None,
                driver: None,
            }]
        },
        disks: disk
            .map(|(used_gb, total_gb)| DiskDto {
                mount: String::new(),
                source: String::new(),
                fstype: String::new(),
                kind: DiskKind::Local,
                used_gb,
                total_gb,
                stale: false,
            })
            .into_iter()
            .collect(),
        ..SysDto::default()
    };
    Some(Cluster {
        sys,
        agents: machines.iter().filter(|m| m.live).map(|m| m.agents).sum(),
        counted: up.len(),
        machines: machines.len(),
    })
}

/// The one link a machine is counted by: its default route, or failing that its
/// busiest. Never all of them, whatever `[ui] net` draws on the rail: a VPN's
/// bytes cross the real link too, and would be counted twice.
fn machine_net(sys: &SysDto) -> Option<&NetDto> {
    net_ifaces(sys, &NetSelect::Mode(NetMode::Auto)).first().map(|&i| &sys.net[i])
}

/// All of a machine's own disks, used and total, or `None` where it reports no
/// disk. Every one of them, whatever `[ui] disks` draws on the rail, and only
/// its own: a share would be counted again by each machine that mounts it, and
/// by the one it lives on.
///
/// The daemon lists a device once. What it cannot fold is a ZFS pool, whose
/// datasets each report the whole pool's free space, so that is added once.
fn machine_disk(sys: &SysDto) -> Option<(f32, f32)> {
    let (mut used, mut free) = (0.0, 0.0);
    let mut pools: Vec<(&str, f32)> = Vec::new();
    for d in sys.disks.iter().filter(|d| d.kind == DiskKind::Local) {
        let avail = (d.total_gb - d.used_gb).max(0.0);
        used += d.used_gb;
        if d.fstype != "zfs" {
            free += avail;
            continue;
        }
        let pool = d.source.split('/').next().unwrap_or_default();
        match pools.iter_mut().find(|(name, _)| *name == pool) {
            Some((_, most)) => *most = most.max(avail),
            None => pools.push((pool, avail)),
        }
    }
    let total = used + free + pools.iter().map(|(_, avail)| avail).sum::<f32>();
    (total > 0.0).then_some((used, total))
}

/// Several histories as one, lined up on their newest samples: weighted, and
/// divided by the weights when `mean`. A shorter one is continued backwards at
/// its first sample, which is how a single trace pads itself.
fn blend<'a>(series: impl Iterator<Item = (&'a [f32], f32)>, mean: bool) -> Vec<f32> {
    let series: Vec<_> = series.filter(|(s, w)| !s.is_empty() && *w > 0.0).collect();
    let len = series.iter().map(|(s, _)| s.len()).max().unwrap_or(0);
    let over = if mean { series.iter().map(|(_, w)| w).sum::<f32>() } else { 1.0 };
    (0..len)
        .map(|i| {
            series.iter().map(|(s, w)| s[(i + s.len()).saturating_sub(len)] * w).sum::<f32>() / over
        })
        .collect()
}

impl Cluster {
    /// The worst of the sums, for the folded row. The disks are in it on a
    /// machine's own terms: not until they are nearly full.
    pub(super) fn read(&self) -> MachineRead {
        MachineRead {
            cpu: self.sys.cpu_pct,
            ram: self.ram_pct(),
            gpu: self.sys.gpus.first().map(|g| g.pct.max(pct_of(g.mem_used_gb, g.mem_total_gb))),
            disk: self.disk_pct().map(|pct| DiskRead { idx: 0, pct, stale: false }),
        }
    }

    fn ram_pct(&self) -> f32 {
        pct_of(self.sys.ram_used_gb, self.sys.ram_total_gb)
    }

    fn disk_pct(&self) -> Option<f32> {
        self.sys.disks.first().map(|d| pct_of(d.used_gb, d.total_gb))
    }

    /// The gauges there is something to draw for, and how many rows each takes.
    fn gauges(&self) -> impl Iterator<Item = (Reading, u16)> {
        [
            (Reading::Cpu, GAUGE_H, self.counted > 0),
            (Reading::Ram, GAUGE_H, self.counted > 0),
            (Reading::Gpu, GAUGE_H, !self.sys.gpus.is_empty()),
            (Reading::Net, NET_GAUGE_H, !self.sys.net.is_empty()),
            (Reading::Disk, DISK_GAUGE_H, !self.sys.disks.is_empty()),
        ]
        .into_iter()
        .filter_map(|(r, h, some)| some.then_some((r, h)))
    }

    /// `4 machines`, or `3 of 4 machines` while one of them is not in the sums.
    fn count_label(&self, room: u16) -> Option<String> {
        let (n, all) = (self.counted, self.machines);
        let long =
            if n == all { format!(" {all} machines ") } else { format!(" {n} of {all} machines ") };
        [long, format!(" {n}/{all} ")].into_iter().find(|s| s.chars().count() as u16 <= room)
    }
}

/// Where everything in the COMPUTE column goes. The drawing and the pointer both
/// read this, so neither can have its own idea of which row is what.
#[derive(Debug, Clone)]
pub struct ComputeLayout {
    /// The cluster's own row, when there is a cluster to show and room for it.
    pub head: Option<u16>,
    /// Its gauges, none while it is folded.
    pub gauges: Vec<(Reading, LRect)>,
    /// The MACHINES rule between the cluster and the list.
    pub sep: Option<u16>,
    /// The machine list: the whole column when there is no cluster.
    pub machines: LRect,
}

pub fn compute_layout(area: LRect, machines: &[MachineRow<'_>], view: &View) -> ComputeLayout {
    layout_of(area, cluster(machines).as_ref(), view)
}

pub(super) fn layout_of(area: LRect, c: Option<&Cluster>, view: &View) -> ComputeLayout {
    let none = ComputeLayout { head: None, gauges: Vec::new(), sep: None, machines: area };
    let Some(c) = c else { return none };
    // The cluster's row and the rule under it.
    let fixed = 2 + (c.machines as u16).min(MACHINES_KEPT);
    if area.height < fixed {
        return none;
    }
    let mut room = area.height - fixed;
    let mut y = area.y + 1;
    let mut gauges = Vec::new();
    if !view.folds.cluster_folded() {
        for (r, h) in c.gauges() {
            if h > room {
                break;
            }
            // Indented under the name, as a machine's own stack is.
            gauges.push((r, LRect::new(area.x + 2, y, area.width.saturating_sub(2), h)));
            (room, y) = (room - h, y + h);
        }
    }
    ComputeLayout {
        head: Some(area.y),
        gauges,
        sep: Some(y),
        machines: LRect::new(area.x, y + 1, area.width, area.y + area.height - y - 1),
    }
}

/// What a press in the COMPUTE column landed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputeHit {
    /// The cluster's row: fold it, or open it.
    Cluster,
    /// One of its gauges: the machines show that reading, or stop.
    Reading(Reading),
    /// The reading named on the MACHINES rule: back to the busiest.
    Busiest,
    /// A machine's block, by its index.
    Machine(usize),
}

pub fn compute_hit(
    cols: &BoothColumns,
    machines: &[MachineRow<'_>],
    view: &View,
    x: u16,
    y: u16,
) -> Option<ComputeHit> {
    let area = cols.compute_rows;
    if !area.contains(x, y) {
        return None;
    }
    let l = compute_layout(area, machines, view);
    if l.head == Some(y) {
        return Some(ComputeHit::Cluster);
    }
    if let Some((r, _)) = l.gauges.iter().find(|(_, r)| y >= r.y && y < r.y + r.height) {
        return Some(ComputeHit::Reading(*r));
    }
    if l.sep == Some(y) {
        let chip = pick_label(view.cluster_pick?);
        let end = area.x + area.width;
        return (x >= end.saturating_sub(chip.chars().count() as u16))
            .then_some(ComputeHit::Busiest);
    }
    booth_compute_machine_at(cols, machines, view, x, y).map(ComputeHit::Machine)
}

fn pick_label(r: Reading) -> String {
    format!(" {} ✕ ", r.label().to_lowercase())
}

/// How many machines are in the sums, let into COMPUTE's top border.
pub(super) fn draw_count(buf: &mut Buffer, b: LRect, c: &Cluster, theme: &Theme) {
    const TITLE: u16 = 11; // `┌ COMPUTE ` and a dash of rule
    let Some(s) = c.count_label(b.width.saturating_sub(TITLE + 1)) else { return };
    let end = b.right() - 1;
    let fg = if c.counted == c.machines { theme.faint } else { theme.attention };
    let x = end.saturating_sub(s.chars().count() as u16);
    put_str(buf, x, b.y, &s, end, Pen::new(fg, theme.ground));
}

/// The cluster's gauges, and the MACHINES rule below them.
pub(super) fn draw_gauges(
    buf: &mut Buffer,
    area: LRect,
    l: &ComputeLayout,
    c: &Cluster,
    pick: Option<Reading>,
    theme: &Theme,
) {
    for &(r, at) in &l.gauges {
        let cells = at.width as usize;
        let pct = match r {
            Reading::Cpu => c.sys.cpu_pct,
            Reading::Ram => c.ram_pct(),
            Reading::Gpu => c.sys.gpus[0].pct,
            Reading::Net => 0.0,
            Reading::Disk => c.disk_pct().unwrap_or_default(),
        };
        let color = theme.role(load_role(pct));
        let (ident, value, hist) = match r {
            Reading::Cpu => (
                c.sys.cpu_threads.map(|t| format!("{t}T")).unwrap_or_default(),
                format!("{pct:.0}%"),
                &c.sys.cpu_hist,
            ),
            Reading::Ram => {
                let gb = cap_pair(c.sys.ram_used_gb, c.sys.ram_total_gb);
                (String::new(), format!("{pct:.0}% {gb}"), &c.sys.ram_hist)
            }
            Reading::Gpu => {
                let g = &c.sys.gpus[0];
                let gb = cap_pair(g.mem_used_gb, g.mem_total_gb);
                (g.name.clone(), format!("{pct:.0}% {gb}"), &g.hist)
            }
            Reading::Net => {
                draw_net_gauge(buf, at, at.y, &c.sys.net[0], "", cells, theme);
                mark_picked(buf, area, at.y, r, pick, theme);
                continue;
            }
            Reading::Disk => {
                let d = &c.sys.disks[0];
                let value = format!("{pct:.0}% {}", cap_pair(d.used_gb, d.total_gb));
                let w = value.chars().count() as u16;
                let head =
                    Head { label: r.label(), ident: "", fit: Fit::Words, value: &value, color };
                gauge_head(buf, at, at.y, head, theme);
                mark_picked(buf, area, at.y, r, pick, theme);
                // A level has no trend to trace, so its one row holds a meter,
                // as a machine's does.
                let x = at.x + 4;
                let meter_w = (at.x + at.width).saturating_sub(w + 1).saturating_sub(x);
                if meter_w >= COMPUTE_METER_MIN {
                    draw_meter(buf, x, at.y, meter_w, pct, color, theme);
                }
                continue;
            }
        };
        let head = Head { label: r.label(), ident: &ident, fit: Fit::Words, value: &value, color };
        gauge_head(buf, at, at.y, head, theme);
        gauge_trace(buf, at, at.y + 1, &braille_trace(hist, cells), color, theme);
        mark_picked(buf, area, at.y, r, pick, theme);
    }

    let Some(y) = l.sep else { return };
    // Joined to the column's box on both sides, like the rail's sections.
    let b = LRect::new(area.x.saturating_sub(1), y, area.width + 2, 1);
    draw_section_sep(buf, b, y, " MACHINES ", theme.rule, theme.ground);
    let end = area.x + area.width;
    let (s, pen) = match pick {
        Some(r) => (pick_label(r), Pen { fg: theme.accent, bg: theme.ground, bold: true }),
        None => (" busiest ".to_string(), Pen::new(theme.faint, theme.ground)),
    };
    let x = end.saturating_sub(s.chars().count() as u16);
    // ` MACHINES ` starts on the column's first cell.
    if x >= area.x + 10 {
        put_str(buf, x, y, &s, end, pen);
    }
}

/// The band behind the picked gauge's first row, and its name lit.
fn mark_picked(
    buf: &mut Buffer,
    area: LRect,
    y: u16,
    r: Reading,
    pick: Option<Reading>,
    theme: &Theme,
) {
    if pick != Some(r) {
        return;
    }
    for x in area.x..area.x + area.width {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_bg(theme.selection);
        }
    }
    let pen = Pen { fg: theme.accent, bg: theme.selection, bold: true };
    put_str(buf, area.x + 2, y, r.label(), area.x + area.width, pen);
}

/// A machine's answer to the picked reading: the words, and the level a meter
/// can draw. Traffic has no full scale, so it has no meter, and neither has a
/// machine without the thing asked about. An empty meter would say 0%.
pub(super) fn machine_reading(
    sys: &SysDto,
    r: Reading,
    theme: &Theme,
) -> (Vec<(String, Color)>, Option<f32>) {
    let level = |s: String, pct: f32| (vec![(s, theme.role(load_role(pct)))], Some(pct));
    match r {
        Reading::Cpu => {
            let t = sys.cpu_threads.or(sys.cpu_cores).map(|t| format!(" {t}T")).unwrap_or_default();
            level(format!("{:.0}%{t}", sys.cpu_pct), sys.cpu_pct)
        }
        Reading::Ram => level(
            cap_pair(sys.ram_used_gb, sys.ram_total_gb),
            pct_of(sys.ram_used_gb, sys.ram_total_gb),
        ),
        Reading::Gpu => match sys.gpus.iter().map(|g| g.pct).reduce(f32::max) {
            Some(pct) => {
                let used = sys.gpus.iter().map(|g| g.mem_used_gb).sum();
                let total = sys.gpus.iter().map(|g| g.mem_total_gb).sum();
                level(format!("{pct:.0}% {}", cap_pair(used, total)), pct)
            }
            None => (vec![("no gpu".to_string(), theme.faint)], None),
        },
        Reading::Net => match machine_net(sys) {
            Some(n) => (
                vec![
                    (format!("↓{} ", fmt_rate(n.rx_bps)), theme.info),
                    (format!("↑{}", fmt_rate(n.tx_bps)), theme.accent),
                ],
                None,
            ),
            None => (vec![("no net".to_string(), theme.faint)], None),
        },
        Reading::Disk => match machine_disk(sys) {
            Some((used, total)) => level(cap_pair(used, total), pct_of(used, total)),
            None => (vec![("no disk".to_string(), theme.faint)], None),
        },
    }
}

/// The cluster on one line, for a terminal too narrow for a COMPUTE column: let
/// into the stage's bottom border, where it costs no row. Readings that do not
/// fit are left off from the right.
pub(super) fn draw_line(buf: &mut Buffer, b: LRect, c: &Cluster, theme: &Theme) {
    if b.width < 12 || b.height < 2 || c.counted == 0 {
        return;
    }
    let (y, end) = (b.y + b.height - 1, b.right() - 2);
    let pct = |p: f32| vec![(format!("{p:.0}%"), theme.role(load_role(p)))];
    let mut x = b.x + 1;
    for (r, _) in c.gauges() {
        let value = match r {
            Reading::Cpu => pct(c.sys.cpu_pct),
            Reading::Ram => pct(c.ram_pct()),
            Reading::Gpu => pct(c.sys.gpus[0].pct),
            Reading::Net => vec![
                (format!("↓{} ", fmt_rate(c.sys.net[0].rx_bps)), theme.info),
                (format!("↑{}", fmt_rate(c.sys.net[0].tx_bps)), theme.accent),
            ],
            Reading::Disk => pct(c.disk_pct().unwrap_or_default()),
        };
        // ` CPU 42% `: a space each side and one between.
        let w = 6 + value.iter().map(|(s, _)| s.chars().count() as u16).sum::<u16>();
        if x + w > end {
            break;
        }
        fill_row(buf, x, y, x + w, theme.ground);
        put_str(buf, x + 1, y, r.label(), end, Pen::new(theme.muted, theme.ground));
        let mut vx = x + 5;
        for (s, fg) in value {
            put_str(buf, vx, y, &s, end, Pen::new(fg, theme.ground));
            vx += s.chars().count() as u16;
        }
        x += w;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{booth_area, booth_columns, draw_compute, page_geom, Page};
    use super::*;
    use ratatui::layout::Rect;

    fn gpu(pct: f32, used: f32, total: f32) -> GpuDto {
        GpuDto {
            pct,
            mem_used_gb: used,
            mem_total_gb: total,
            hist: vec![pct; 4],
            name: "RTX 4090".into(),
            temp_c: None,
            power_w: None,
        }
    }

    fn net(name: &str, kind: NetKind, default_route: bool, rx: f32, tx: f32) -> NetDto {
        NetDto {
            name: name.into(),
            rx_bps: rx,
            tx_bps: tx,
            rx_hist: vec![rx; 4],
            tx_hist: vec![tx; 4],
            kind,
            carrier: true,
            default_route,
            speed_mbps: None,
            driver: None,
        }
    }

    fn disk(source: &str, kind: DiskKind, used_gb: f32, total_gb: f32) -> DiskDto {
        let fstype = if source.starts_with("/dev/") { "ext4" } else { "zfs" }.to_string();
        let (mount, source) = (format!("/mnt/{source}"), source.to_string());
        DiskDto { mount, source, fstype, kind, used_gb, total_gb, stale: false }
    }

    fn sys(threads: u16, cpu: f32, ram: (f32, f32)) -> SysDto {
        SysDto {
            cpu_pct: cpu,
            cpu_hist: vec![cpu; 4],
            cpu_threads: Some(threads),
            ram_used_gb: ram.0,
            ram_total_gb: ram.1,
            ram_hist: vec![ram.0 / ram.1 * 100.0; 4],
            net: vec![net("eth0", NetKind::Wired, true, 1e6, 2e5)],
            disks: vec![disk("/dev/sda1", DiskKind::Local, 300.0, 900.0)],
            ..Default::default()
        }
    }

    /// The machines of the mockup.
    fn fleet() -> [SysDto; 4] {
        let local = SysDto { gpus: vec![gpu(8.0, 2.0, 12.0)], ..sys(16, 34.0, (33.0, 79.0)) };
        let build = sys(32, 71.0, (41.0, 126.0));
        let rack = SysDto {
            gpus: vec![gpu(97.0, 22.0, 24.0), gpu(88.0, 20.0, 24.0)],
            ..sys(24, 22.0, (58.0, 126.0))
        };
        [local, build, rack, sys(10, 12.0, (7.0, 16.0))]
    }

    fn rows(s: &[SysDto; 4]) -> [MachineRow<'_>; 4] {
        let row = |label, sys, agents| MachineRow { label, sys, agents, live: true };
        [row("local", &s[0], 6), row("build-01", &s[1], 2), row("gpu-box", &s[2], 2), {
            row("mini", &s[3], 1)
        }]
    }

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 0.05, "{a} is not {b}");
    }

    #[test]
    fn a_cluster_is_sums_and_not_an_average_of_percentages() {
        let s = fleet();
        let c = cluster(&rows(&s)).unwrap();
        // 34.6 busy threads of 82. The mean of the four percentages is 34.75.
        close(c.sys.cpu_pct, 42.24);
        assert_eq!(c.sys.cpu_threads, Some(82));
        assert_eq!((c.sys.ram_used_gb, c.sys.ram_total_gb), (139.0, 347.0));
        // Over the three cards, not over the two machines holding them.
        close(c.sys.gpus[0].pct, 64.33);
        assert_eq!((c.sys.gpus[0].mem_used_gb, c.sys.gpus[0].mem_total_gb), (44.0, 60.0));
        assert_eq!(c.sys.gpus[0].name, "3 cards");
        close(c.sys.net[0].rx_bps / 1e6, 4.0);
        assert_eq!((c.sys.disks[0].used_gb, c.sys.disks[0].total_gb), (1200.0, 3600.0));
        assert_eq!((c.agents, c.counted, c.machines), (11, 4, 4));
        // The traces end where the readings are.
        close(*c.sys.cpu_hist.last().unwrap(), c.sys.cpu_pct);
        close(*c.sys.ram_hist.last().unwrap(), 139.0 / 347.0 * 100.0);
    }

    #[test]
    fn one_machine_is_not_a_cluster() {
        let s = fleet();
        assert!(cluster(&rows(&s)[..1]).is_none());
        let area = LRect::new(0, 0, 30, 20);
        let l = compute_layout(area, &rows(&s)[..1], &View::default());
        assert_eq!((l.head, l.sep, l.machines), (None, None, area));
    }

    #[test]
    fn a_machine_that_is_away_is_out_of_the_sums_and_the_traces() {
        let s = fleet();
        let mut ms = rows(&s);
        ms[1].live = false;
        let c = cluster(&ms).unwrap();
        assert_eq!((c.counted, c.machines, c.agents), (3, 4, 9));
        assert_eq!(c.sys.ram_total_gb, 221.0);
        // No cliff: its past goes with it.
        close(c.sys.cpu_hist[0], c.sys.cpu_pct);
        assert_eq!(c.count_label(40).unwrap(), " 3 of 4 machines ");
        assert_eq!(c.count_label(8).unwrap(), " 3/4 ");

        // Connected, but nothing measured yet: not a machine with no RAM.
        let empty = SysDto::default();
        ms[1] = MachineRow { label: "build-01", sys: &empty, agents: 0, live: true };
        assert_eq!(cluster(&ms).unwrap().counted, 3);

        // And with every one of them away there is nothing to divide by.
        ms.iter_mut().for_each(|m| m.live = false);
        let c = cluster(&ms).unwrap();
        assert_eq!((c.counted, c.sys.cpu_pct), (0, 0.0));
        assert_eq!(c.gauges().count(), 0);
    }

    #[test]
    fn a_tunnels_bytes_are_not_counted_twice() {
        let mut s = fleet();
        s[0].net = vec![
            net("lo", NetKind::Loopback, false, 9e9, 9e9),
            net("wg0", NetKind::Vpn, false, 5e6, 0.0),
            net("eth0", NetKind::Wired, true, 6e6, 1e5),
        ];
        close(cluster(&rows(&s)).unwrap().sys.net[0].rx_bps / 1e6, 9.0);
    }

    /// A machine's own disks, all of them, and each of them once.
    #[test]
    fn storage_is_every_disk_a_machine_has_and_no_one_elses() {
        let mut s = fleet();
        s[0].disks = vec![
            disk("/dev/nvme0n1p2", DiskKind::Local, 100.0, 900.0),
            disk("/dev/sdb1", DiskKind::Local, 500.0, 3600.0),
            disk("/dev/nas", DiskKind::Network, 9000.0, 9900.0),
            disk("/dev/loop3", DiskKind::Layer, 1.0, 1.0),
            disk("/dev/shm", DiskKind::Memory, 1.0, 40.0),
        ];
        assert_eq!(machine_disk(&s[0]), Some((600.0, 4500.0)));
        // Two datasets of one pool with 700 free, and a pool of its own.
        s[1].disks = vec![
            disk("tank/home", DiskKind::Local, 200.0, 900.0),
            disk("tank/vm", DiskKind::Local, 100.0, 800.0),
            disk("fast", DiskKind::Local, 50.0, 100.0),
        ];
        assert_eq!(machine_disk(&s[1]), Some((350.0, 1100.0)));
        s[2].disks.clear();
        assert_eq!(machine_disk(&s[2]), None);

        let c = cluster(&rows(&s)).unwrap();
        assert_eq!((c.sys.disks[0].used_gb, c.sys.disks[0].total_gb), (1250.0, 6500.0));
        // Folded, it is the cards that are worst off, until the disks are full.
        assert_eq!(c.read().pressure().label, "GPU");
        s.iter_mut().for_each(|s| s.disks = vec![disk("/dev/sda1", DiskKind::Local, 97.0, 100.0)]);
        let p = cluster(&rows(&s)).unwrap().read().pressure();
        assert_eq!((p.label, p.pct.round()), ("DSK", 97.0));

        // And with none reported there is no row to draw.
        s.iter_mut().for_each(|s| s.disks.clear());
        assert!(cluster(&rows(&s)).unwrap().gauges().all(|(r, _)| r != Reading::Disk));
    }

    #[test]
    fn a_machine_with_no_thread_count_weighs_what_the_others_do() {
        let mut s = fleet();
        s[3].cpu_threads = None;
        let c = cluster(&rows(&s)).unwrap();
        // 24, the mean of 16, 32 and 24.
        close(c.sys.cpu_pct, (544.0 + 2272.0 + 528.0 + 288.0) / 96.0);
        assert_eq!(c.sys.cpu_threads, None, "a total with a guess in it is not printed");
    }

    #[test]
    fn histories_line_up_on_their_newest_sample() {
        let (long, short) = ([1.0, 2.0, 3.0, 4.0], [10.0, 20.0]);
        let both = || [(&long[..], 1.0), (&short[..], 1.0)].into_iter();
        assert_eq!(blend(both(), false), [11.0, 12.0, 13.0, 24.0]);
        assert_eq!(blend(both(), true), [5.5, 6.0, 6.5, 12.0]);
        assert!(blend([(&[][..], 1.0)].into_iter(), true).is_empty());
    }

    /// What is drawn on a row is what a press on it does, at every height, and
    /// the cluster never takes the machines' last four rows.
    #[test]
    fn every_row_of_the_column_answers_for_what_is_drawn_on_it() {
        let s = fleet();
        let ms = rows(&s);
        let geom = page_geom(140, 40, &View { page: Page::Booth, ..Default::default() });
        for height in 1..=32 {
            for (folded, pick) in [
                (false, None),
                (true, None),
                (false, Some(Reading::Gpu)),
                (true, Some(Reading::Net)),
            ] {
                let mut view = View { page: Page::Booth, cluster_pick: pick, ..Default::default() };
                if folded {
                    view.folds.toggle_cluster();
                }
                let area = LRect::new(1, 0, 31, height);
                let cols = super::super::BoothColumns {
                    compute_rows: area,
                    ..booth_columns(booth_area(140, &geom))
                };
                let mut b = Buffer::empty(Rect::new(0, 0, 33, height));
                draw_compute(&mut b, area, &ms, &view, &Theme::default());
                let line = |y: u16| -> String {
                    (1..32).map(|x| b.cell((x, y)).unwrap().symbol().to_string()).collect()
                };
                let hit = |x, y| compute_hit(&cols, &ms, &view, x, y);

                let l = compute_layout(area, &ms, &view);
                assert_eq!(l.head.is_some(), height >= 6, "height {height}");
                let mut listed = 0;
                let mut reading = None;
                for y in 0..height {
                    let text = line(y);
                    match hit(2, y) {
                        Some(ComputeHit::Cluster) => {
                            let mark = if folded { "> cluster" } else { "v cluster" };
                            assert!(text.starts_with(mark), "{text:?}");
                        }
                        Some(ComputeHit::Reading(r)) => {
                            if reading != Some(r) {
                                assert!(text.trim_start().starts_with(r.label()), "{text:?}");
                            }
                            reading = Some(r);
                        }
                        Some(ComputeHit::Machine(i)) => {
                            assert!(text.contains(ms[i].label), "{text:?}");
                            listed += 1;
                        }
                        Some(ComputeHit::Busiest) => panic!("only on the word: {text:?}"),
                        None => assert!(text.trim().is_empty() || Some(y) == l.sep, "{text:?}"),
                    }
                }
                assert_eq!(listed, height.min(4), "height {height}");
                if let Some(y) = l.sep {
                    assert!(line(y).contains("MACHINES"), "{:?}", line(y));
                    let want = pick.map(|_| ComputeHit::Busiest);
                    assert_eq!(hit(29, y), want, "{:?}", line(y));
                }
                if folded {
                    assert!(l.gauges.is_empty());
                } else if height == 32 {
                    assert_eq!(l.gauges.len(), 5);
                    // One row: its name, how full as a bar, and the numbers.
                    let text = line(l.gauges[4].1.y);
                    assert!(text.trim().starts_with("DSK ██"), "{text:?}");
                    assert!(text.ends_with(" 33% 1.2/3.5T"), "{text:?}");
                }
            }
        }
    }

    #[test]
    fn a_picked_reading_is_what_every_machine_shows() {
        let s = fleet();
        let ms = rows(&s);
        let list = |pick| -> Vec<String> {
            let view = View { page: Page::Booth, cluster_pick: pick, ..Default::default() };
            let area = LRect::new(1, 0, 31, 20);
            let mut b = Buffer::empty(Rect::new(0, 0, 33, 20));
            draw_compute(&mut b, area, &ms, &view, &Theme::default());
            let y = compute_layout(area, &ms, &view).machines.y;
            (y..y + 4)
                .map(|y| (1..32).map(|x| b.cell((x, y)).unwrap().symbol()).collect::<String>())
                .collect()
        };
        // `local` first, then by name.
        let ends = |rows: Vec<String>, want: [&str; 4]| {
            for (row, want) in rows.iter().zip(want) {
                assert!(row.ends_with(want), "{row:?} should end {want:?}");
            }
        };
        ends(list(None), ["RAM  42%", "CPU  71%", "GPU  97%", "RAM  44%"]);
        ends(list(Some(Reading::Cpu)), ["6 34% 16T", "71% 32T", "22% 24T", "12% 10T"]);
        ends(list(Some(Reading::Ram)), ["33/79G", "41/126G", "58/126G", "7/16G"]);
        ends(list(Some(Reading::Net)), ["↓1.0M ↑200k"; 4]);
        ends(list(Some(Reading::Disk)), ["300/900G"; 4]);
        let gpu = list(Some(Reading::Gpu));
        ends(gpu.clone(), ["8% 2/12G", "no gpu", "97% 42/48G", "no gpu"]);
        // Nothing to measure is not 0%: no meter, where `local` at 8% has one.
        let meter = |row: &str| row.contains('█');
        assert!(meter(&gpu[0]) && !meter(&gpu[1]), "{gpu:?}");
    }

    /// Too narrow for the column, the totals are on the stage's border.
    #[test]
    fn a_narrow_terminal_gets_the_cluster_on_one_line() {
        let s = fleet();
        let c = cluster(&rows(&s)).unwrap();
        let line = |w: u16| -> String {
            let mut b = Buffer::empty(Rect::new(0, 0, w, 4));
            draw_line(&mut b, LRect::new(0, 0, w, 4), &c, &Theme::default());
            (0..w).map(|x| b.cell((x, 3)).unwrap().symbol().to_string()).collect()
        };
        assert_eq!(line(60).trim(), "CPU 42%  RAM 40%  GPU 64%  NET ↓4.0M ↑800k  DSK 33%");
        assert_eq!(line(30).trim(), "CPU 42%  RAM 40%  GPU 64%");
        assert_eq!(line(10).trim(), "");
    }
}
