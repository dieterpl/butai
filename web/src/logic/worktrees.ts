// Worktrees: the checkouts of one repository, drawn as one project.
//
// The port of `chrome/worktrees.rs` and of `project_chips`, `rail_trees` and
// `hold_tab` from `crates/butai-client/`. A workspace is one folder and a
// worktree is one folder, so a worktree *is* a workspace; what makes several of
// them one project is that the daemon reports the same `checkout.key` for each.
// Pure, so `test/worktrees.test.ts` runs it without a browser or a daemon.

import type { BranchesDto, CheckoutDto, WorktreeDto } from "../protocol/generated/protocol.ts";
import { daemonOf, qid, type Qid } from "./events.ts";

/// What of a workspace these rules read. A daemon from before 1.6 sends no
/// `checkout`, and its workspaces are then a project each, as they always were.
export interface Place {
  id: Qid;
  daemon?: string | null;
  name: string;
  cwd?: string;
  checkout?: CheckoutDto | null;
}

/// What a worktree is called: its branch, or where its detached HEAD is.
export function treeName(at: { branch: string | null; head: string }): string {
  return at.branch ?? `at ${at.head.slice(0, 7)}`;
}

/// Two workspaces with the same key are worktrees of one project. It carries the
/// machine, because two of them can have one path in common.
export function projectKey(w: Place): string {
  const daemon = w.daemon ?? daemonOf(w.id) ?? "";
  return w.checkout ? `${daemon}:${w.checkout.key}` : `#${w.id}`;
}

/// `list` gathered into projects, each where its first checkout was, with the
/// main one ahead of the rest.
export function projectsOf<T extends Place>(list: readonly T[]): T[][] {
  const groups = new Map<string, T[]>();
  for (const w of list) {
    const key = projectKey(w);
    const group = groups.get(key);
    if (group) group.push(w);
    else groups.set(key, [w]);
  }
  const main = (w: T) => (w.checkout?.is_main ? 0 : 1);
  return [...groups.values()].map((g) => g.sort((a, b) => main(a) - main(b)));
}

/// What a project is called, by one of its checkouts: a worktree goes by its
/// project unless it was given a name of its own.
export function projectName(w: Place): string {
  const folder = (w.cwd ?? "").replace(/[/\\]+$/, "").split(/[/\\]/).pop();
  return w.checkout && !w.checkout.is_main && folder === w.name ? w.checkout.project : w.name;
}

/// One tab: a project, and the checkout that pressing it goes to.
export interface Chip<T extends Place> {
  key: string;
  name: string;
  trees: T[];
  target: T;
}

/// One tab per project. `here` is the workspace on screen and `last` the one
/// each project was last seen in; `asks` puts a question ahead of both, except
/// in the project you are in already.
export function projectChips<T extends Place>(
  list: readonly T[],
  here: Qid | null,
  last: ReadonlyMap<string, Qid>,
  asks: (w: T) => boolean,
): Chip<T>[] {
  return projectsOf(list).map((trees) => {
    const key = projectKey(trees[0]!);
    const target =
      trees.find((w) => w.id === here) ?? trees.find(asks) ?? trees.find((w) => w.id === last.get(key)) ?? trees[0]!;
    return { key, name: projectName(trees[0]!), trees, target };
  });
}

/// Files changed and commits not pushed, or nothing.
export function treeNote(w: { changes?: unknown; checkout?: CheckoutDto | null }): string {
  const ch = w.changes as { conflicted?: unknown[]; unstaged?: unknown[]; staged?: unknown[] } | number | null | undefined;
  // A file staged in part is in both lists and is still one file.
  const files =
    typeof ch === "number"
      ? ch
      : new Set([...(ch?.conflicted ?? []), ...(ch?.unstaged ?? []), ...(ch?.staged ?? [])].map((f) => (f as { path: string }).path))
          .size;
  const ahead = w.checkout?.ahead ?? 0;
  return [files ? `±${files}` : "", ahead ? `↑${ahead}` : ""].filter(Boolean).join(" ");
}

/// The worktrees on disk that are not open, beside open ones or on their own.
export function notOpen(count: number, beside: boolean): string {
  if (beside) return `${count} more not open…`;
  return count === 1 ? "1 worktree not open…" : `${count} worktrees not open…`;
}

// ---------------------------------------------------------------------------
// The WORKTREE window: go to one that exists, or make one. Both are the one
// question "which branch", so a name typed filters what is there and offers to
// create what is not.
// ---------------------------------------------------------------------------

/// What the daemon says about a repository when the window opens.
export interface Trees {
  daemon: string;
  project: string;
  trees: readonly WorktreeDto[];
  branches: BranchesDto["branches"];
  agents: readonly string[];
  /// The agent offered first.
  preferred: string | null;
}

export type Choice =
  | { kind: "tree"; tree: WorktreeDto }
  /// Make one called what was typed. `existing`: that is a branch already, and
  /// only the checkout of it is missing.
  | { kind: "create"; branch: string; existing: boolean };

export function treeChoices(t: Trees, typed: string): Choice[] {
  const name = typed.trim();
  const q = name.toLowerCase();
  const exact = (w: WorktreeDto) => w.branch === name;
  const folder = (p: string) => p.replace(/[/\\]+$/, "").split(/[/\\]/).pop() ?? p;
  const hits = t.trees
    .filter((w) => !w.prunable && (treeName(w).toLowerCase().includes(q) || folder(w.path).toLowerCase().includes(q)))
    // A whole name and enter goes to it, whatever else has the same letters.
    .sort((a, b) => Number(exact(b)) - Number(exact(a)))
    .map((tree): Choice => ({ kind: "tree", tree }));
  // Creating comes last: half a name and enter means the one that is there, and
  // getting that wrong leaves a branch and a folder behind.
  if (name && !t.trees.some(exact)) hits.push({ kind: "create", branch: name, existing: t.branches.includes(name) });
  return hits;
}

/// Why git would refuse `name` as a branch, or null. The common ones only: the
/// daemon and git still have the last word.
export function badBranch(name: string): string | null {
  if (/^[-/.]|[/.]$|\.lock$/.test(name)) return "a branch cannot start or end like that";
  // eslint-disable-next-line no-control-regex
  if (/[\s\x00-\x1f\x7f~^:?*[\\]|\.\.|\/\/|@\{/.test(name)) return "a branch cannot have that in its name";
  return null;
}

/// Where a new worktree goes: beside the project's own checkout, named after
/// both. A slash in the branch flattens, or it would be two folders down.
export function siblingPath(trees: readonly WorktreeDto[], branch: string): string {
  const main = (trees.find((t) => t.is_main) ?? trees[0])?.path ?? "";
  return `${main.replace(/[/\\]+$/, "")}-${branch.replaceAll("/", "-")}`;
}

/// The open checkouts a new branch can start from, which is also where git runs.
export function bases(t: Trees): { branch: string; ws: Qid }[] {
  return t.trees.flatMap((w) => (w.workspace == null ? [] : [{ branch: treeName(w), ws: qid(t.daemon, w.workspace) }]));
}
