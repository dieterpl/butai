// COMPUTE's rows, and the `cluster` block on top of them.
//
// The cluster is a block like a machine's: the same row when it is folded, the
// same card and gauges when it is open, and the same press on its name to go
// between the two. What it adds is that its gauges are buttons. Pressing one
// switches the machines below from their busiest reading to that one, and
// pointing at it says how much of it each machine is using.

import type { KeyboardEvent, ReactNode } from "react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { Gauge } from "@/components/Gauge";
import { Meter } from "@/components/Meter";
import { Row } from "@/components/Row";
import { SectionTitle } from "@/components/SectionTitle";
import { cn } from "@/lib/utils";
import { clusterSplit, type Cluster, type Part, type Reading } from "@/logic/cluster.ts";
import { machinePressure, type MachineRow } from "@/logic/fleet.ts";

import { capPair, clusterGauges, loadTone, num, rate } from "./parts.ts";

/// `↓42M ↑3.3M`, each half in its direction's colour; anything else as it is.
function Words({ text }: { text: string }) {
  if (!text.startsWith("↓")) return text;
  const [down, up] = text.split(" ");
  return <><span className="text-info">{down}</span> <span className="text-primary">{up}</span></>;
}

/// One collapsed row: a machine's, or the cluster's.
export function SummaryRow({ label, title, agents, text, pct, tone, onSelect }: {
  label: string;
  title?: string | undefined;
  agents?: number | undefined;
  text: string;
  /// `null` is no meter, which is not a meter at zero.
  pct: number | null;
  tone?: "bad" | undefined;
  onSelect: () => void;
}) {
  return (
    <Row compact onSelect={onSelect} title={title}>
      <span className="text-dim">&gt;</span>
      <span className="min-w-0 truncate">{label}</span>
      {pct == null ? <span className="flex-1" /> : <Meter value={pct} tone={loadTone(pct)} className="w-auto flex-1" />}
      {agents == null ? null : <span className="text-dim">{agents}</span>}
      <span className={cn("shrink-0 whitespace-nowrap pl-1", tone === "bad" || (pct ?? 0) >= 85 ? "text-bad" : "text-dim")}>
        <Words text={text} />
      </span>
    </Row>
  );
}

const OF: Record<Reading, string> = {
  CPU: "busy threads",
  RAM: "in use",
  GPU: "memory in use",
  NET: "down and up",
  DSK: "in use",
};

function amount(r: Reading, p: Part): ReactNode {
  if (p.net) return <Words text={`↓${rate(p.net.rx_bps)} ↑${rate(p.net.tx_bps)}`} />;
  if (r === "DSK") return capPair(p.used, p.total ?? 0);
  // No thread count, so no number of busy threads either: its percentage.
  if (p.total == null) return `${num(p.used * 100)}%`;
  return <>{p.used.toFixed(1)}<span className="text-dim">/{num(p.total)}{r === "CPU" ? "T" : "G"}</span></>;
}

/// Who a gauge is made of, largest first.
function Split({ r, parts }: { r: Reading; parts: Part[] }) {
  return (
    <div data-cluster-split={r} className="grid grid-cols-[auto_8ch_auto] items-center gap-x-2 py-1 font-mono">
      <div className="col-span-3">{r} <span className="text-dim">{OF[r]}</span></div>
      {parts.map((p) => (
        <div key={p.label} className="contents">
          <span className="truncate">{p.label}</span>
          <Meter value={p.share * 100} tone="accent" aria-label={`${p.label}'s share`} />
          <span className="text-right">{amount(r, p)}</span>
        </div>
      ))}
    </div>
  );
}

export function ClusterBlock({ c, machines, folded, onFold, pick, onPick }: {
  c: Cluster;
  machines: readonly MachineRow[];
  folded: boolean;
  onFold: () => void;
  pick: Reading | null;
  onPick: (r: Reading | null) => void;
}) {
  if (folded) {
    const p = machinePressure(c.sys);
    return (
      <SummaryRow
        label="cluster"
        title="Every connected machine, added up"
        agents={c.counted ? c.agents : undefined}
        text={c.counted ? `${p.label} ${num(p.pct)}%` : "away"}
        pct={c.counted ? p.pct : null}
        tone={c.counted ? undefined : "bad"}
        onSelect={onFold}
      />
    );
  }
  return (
    <Card className="gap-0 overflow-hidden py-0">
      <SectionTitle
        action={<Badge variant={c.counted ? "outline" : "destructive"}>{c.counted ? `${c.agents} agents` : "unreachable"}</Badge>}
        onClick={onFold}
      >
        <span className="mr-1 font-mono text-dim">v</span>
        cluster
      </SectionTitle>
      <div className="py-1">
        {clusterGauges(c).map(({ reading: r, key, ...g }) => {
          const press = () => onPick(pick === r ? null : r);
          return (
            <Tooltip key={key}>
              <TooltipTrigger asChild>
                <div
                  role="button"
                  tabIndex={0}
                  aria-pressed={pick === r}
                  data-cluster-reading={r}
                  className={cn(
                    "cursor-pointer outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    pick === r ? "bg-sel" : "hover:bg-muted",
                  )}
                  onClick={press}
                  onKeyDown={(e: KeyboardEvent) => {
                    if (e.key !== "Enter" && e.key !== " ") return;
                    // Ours, not the fleet's `enter`.
                    e.preventDefault();
                    e.stopPropagation();
                    press();
                  }}
                >
                  <Gauge label={g.label} value={g.value} tone={g.tone} text={g.text} history={g.history} traffic={g.traffic} />
                </div>
              </TooltipTrigger>
              <TooltipContent side="left" align="start" sideOffset={12}>
                <Split r={r} parts={clusterSplit(machines, r)} />
              </TooltipContent>
            </Tooltip>
          );
        })}
      </div>
    </Card>
  );
}

/// The rule between the cluster and the machines. It says which reading they
/// show, and takes them back to the busiest.
export function MachinesRule({ pick, onPick }: { pick: Reading | null; onPick: (r: null) => void }) {
  return (
    <SectionTitle
      action={pick ? (
        <Button size="sm" variant="ghost" className="text-primary" title="Back to each machine's busiest reading" onClick={() => onPick(null)}>
          {pick.toLowerCase()} ✕
        </Button>
      ) : <span className="px-1 text-dim">busiest</span>}
    >
      machines
    </SectionTitle>
  );
}

/// The cluster on one line, for a screen with no COMPUTE column. Two on a phone
/// too narrow for all five readings, rather than the last of them cut off.
export function ClusterLine({ c, className }: { c: Cluster; className?: string }) {
  const tone = { ok: "text-ok", warn: "text-warn", bad: "text-bad" } as Record<string, string>;
  return (
    <div data-cluster-line className={cn("flex min-h-row shrink-0 flex-wrap items-center gap-x-2 whitespace-nowrap px-1 font-mono text-12", className)}>
      {clusterGauges(c).map((g) => (
        <span key={g.key}>
          <span className="text-dim">{g.reading}</span>{" "}
          {g.reading === "NET" ? <Words text={g.text} /> : <span className={tone[g.tone]}>{num(g.value)}%</span>}
        </span>
      ))}
    </div>
  );
}
