// The two windows about worktrees: go to one or make one, and close or remove
// one. The terminal's WORKTREE window and its close question.
//
// Both keep what went wrong inside themselves. Git refuses for reasons worth
// reading ("already checked out at …"), and a toast over a window that has gone
// leaves someone typing the branch again.

import { useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Notice } from "@/components/Notice";
import { Row } from "@/components/Row";
import { Window } from "@/components/Window";
import type { Qid } from "@/logic/events.ts";
import { badBranch, bases, treeChoices, treeName, type Choice, type Trees } from "@/logic/worktrees.ts";

const NO_AGENT = "no agent";

export interface WorktreeWindowProps {
  /** Read the repository. Rejects with the reason when there is nothing to list. */
  read: () => Promise<Trees>;
  /** Open `choice`, made from `base` when it does not exist. Rejects with why not. */
  open: (trees: Trees, choice: Choice, base: Qid, agent: string | null) => Promise<void>;
  onClose: () => void;
}

export function WorktreeWindow({ read, open, onClose }: WorktreeWindowProps) {
  const [trees, setTrees] = useState<Trees | null>(null);
  const [typed, setTyped] = useState("");
  const [sel, setSel] = useState(0);
  const [agent, setAgent] = useState(NO_AGENT);
  const [from, setFrom] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let alive = true;
    read().then(
      (t) => {
        if (!alive) return;
        setTrees(t);
        setAgent(t.preferred ?? NO_AGENT);
      },
      (e: unknown) => alive && setError(said(e)),
    );
    return () => {
      alive = false;
    };
  }, []);

  const choices = trees ? treeChoices(trees, typed) : [];
  const at = Math.min(sel, Math.max(0, choices.length - 1));
  const chosen = choices[at];
  const starts = trees ? bases(trees) : [];
  const base = starts[from] ?? starts[0];

  const go = async (choice: Choice | undefined) => {
    if (!trees || !choice || !base || busy) return;
    const bad = choice.kind === "create" ? badBranch(choice.branch) : null;
    if (bad) {
      setError(bad);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await open(trees, choice, base.ws, agent === NO_AGENT ? null : agent);
      onClose();
    } catch (e) {
      setError(said(e));
      setBusy(false);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => { if (!o) onClose(); }}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>worktree{trees ? ` · ${trees.project}` : ""}</DialogTitle>
        </DialogHeader>
        <Input
          autoFocus
          aria-label="Branch"
          placeholder="a branch: type to find one, or to make one"
          value={typed}
          onChange={(e) => {
            setTyped(e.target.value);
            setSel(0);
            setError(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "ArrowDown" || e.key === "ArrowUp") {
              e.preventDefault();
              setSel(Math.max(0, Math.min(choices.length - 1, at + (e.key === "ArrowDown" ? 1 : -1))));
            } else if (e.key === "Enter") {
              e.preventDefault();
              void go(chosen);
            }
          }}
        />
        <div role="listbox" aria-label="worktrees" className="max-h-[40vh] overflow-y-auto">
          {!trees && !error ? <p className="px-1 text-dim">reading…</p> : null}
          {trees && !choices.length ? <p className="px-1 text-dim">type a name to create one</p> : null}
          {choices.map((c, i) => (
            <Row
              key={c.kind === "tree" ? c.tree.path : "create"}
              selected={i === at}
              ref={i === at ? (el: HTMLDivElement | null) => el?.scrollIntoView({ block: "nearest" }) : undefined}
              onSelect={() => void go(c)}
              title={c.kind === "tree" ? c.tree.path : undefined}
            >
              {c.kind === "tree" ? (
                <>
                  <span className="min-w-0 flex-1 truncate text-worktree">{treeName(c.tree)}</span>
                  <span className="shrink-0 text-dim">{c.tree.workspace == null ? "not open" : "open"}</span>
                </>
              ) : (
                <span className="min-w-0 truncate">
                  {c.existing ? `+ check out branch ${c.branch}` : `+ create ${c.branch} from ${base?.branch ?? "HEAD"}`}
                </span>
              )}
            </Row>
          ))}
        </div>
        {trees ? (
          <div className="flex flex-wrap items-center gap-3">
            <Pick label="start" value={agent} options={[NO_AGENT, ...trees.agents]} onPick={setAgent} />
            {chosen?.kind === "create" && !chosen.existing && starts.length > 1 ? (
              <Pick
                label="from"
                value={base?.branch ?? ""}
                options={starts.map((b) => b.branch)}
                onPick={(b) => setFrom(starts.findIndex((s) => s.branch === b))}
              />
            ) : null}
          </div>
        ) : null}
        {error ? <Notice variant="bad" className="p-2" role="alert">{error}</Notice> : null}
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>Cancel</Button>
          <Button disabled={busy || !chosen} onClick={() => void go(chosen)}>
            {busy ? "Working…" : chosen?.kind === "create" ? "Create" : "Open"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function Pick({ label, value, options, onPick }: {
  label: string;
  value: string;
  options: readonly string[];
  onPick: (value: string) => void;
}) {
  return (
    <label className="flex items-center gap-2">
      <span className="text-dim">{label}</span>
      <Select value={value} onValueChange={onPick}>
        <SelectTrigger aria-label={label}><SelectValue /></SelectTrigger>
        <SelectContent>
          {options.map((o) => <SelectItem key={o} value={o}>{o}</SelectItem>)}
        </SelectContent>
      </Select>
    </label>
  );
}

/** `x` on a worktree: close it, or close it and delete its folder. */
export function CloseWorktreeWindow({ name, agents, close, remove, onClose }: {
  name: string;
  agents: number;
  close: () => Promise<void>;
  remove: () => Promise<void>;
  onClose: () => void;
}) {
  return (
    <Window
      tone="warn"
      title={`worktree ${name}`}
      lead={[
        "Close it: the folder and the branch stay.",
        "Remove it: deletes the folder, and the branch if it is merged. Refused when that would lose work.",
        ...(agents ? [`Both end ${agents === 1 ? "the agent" : `the ${agents} agents`} in it.`] : []),
      ]}
      onClose={onClose}
      actions={[
        { label: "Cancel", autoFocus: true, run: () => undefined },
        { label: "Close it", run: close },
        { label: "Remove it", destructive: true, run: remove },
      ]}
    />
  );
}

function said(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}
