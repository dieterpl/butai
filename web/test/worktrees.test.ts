// Worktrees of one repository are one project: in the tab bar, in the rail and
// in BOOTH. The mirror of the worktree tests in `crates/butai-client/`.
//
// Two machines with the same repository at the same path, and the same
// workspace ids, on purpose: a project that forgot which machine it is on would
// gather both into one tab.

import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { FAVICON } from "../server/static.ts";
import { applyWorkspaceDetail, mergeWorkspaces, type Qid, type QualifiedWorkspace } from "../src/logic/events.ts";
import {
  HomeRowKind, NO_FOLDS, allAgentRows, fleetSpaces, homePreview, homeRows, machineRows, toggleAllSpaces,
  type DaemonEntry, type Folds,
} from "../src/logic/fleet.ts";
import {
  badBranch, bases, notOpen, projectChips, projectName, projectsOf, siblingPath, treeChoices, treeNote, type Trees,
} from "../src/logic/worktrees.ts";
import type { WorkspaceSummary, WorktreeDto } from "../src/protocol/generated/protocol.ts";

const ws = (id: string, name: string, branch: string | null, closed = 0, agents: { pane: number; state: string }[] = []) => {
  const daemon = id.split(":")[0]!;
  return {
    id, daemon, name, cwd: `/code/${name}`, stage: null, changes: null, processes: [],
    agents: agents.map((a) => ({ ...a, pane: `${daemon}:${a.pane}`, title: `t${a.pane}` })),
    checkout: branch == null ? null : {
      key: "/code/butai/.git", project: "butai", is_main: branch === "main", branch, head: "d6f58581234", ahead: 0,
      closed: Array.from({ length: closed }, (_, i) => ({ path: `/code/c${i}`, branch: null })),
    },
  } as unknown as QualifiedWorkspace;
};
// The worktree was opened first, and `notes` between the two.
const all = [
  ws("a:1", "butai-fold", "fold", 2, [{ pane: 1, state: "idle" }]),
  ws("a:2", "notes", null, 0, [{ pane: 2, state: "waiting" }]),
  ws("a:3", "butai", "main", 2, [{ pane: 3, state: "idle" }, { pane: 4, state: "waiting" }]),
  ws("b:1", "butai", "main"),
];
const roster = [{ key: "a", label: "a" }, { key: "b", label: "b" }] as DaemonEntry[];
const fleet = (list: QualifiedWorkspace[], folds: Folds = NO_FOLDS) => {
  const agents = allAgentRows(list, roster);
  const spaces = fleetSpaces(list, roster, agents, null);
  return { agents, spaces, rows: homeRows(spaces, machineRows(roster, agents), folds) };
};
const shape = (rows: ReturnType<typeof homeRows>) => rows.map((r) => {
  switch (r.kind) {
    case HomeRowKind.Machine: return `machine:${r.label}`;
    case HomeRowKind.Project: return `project:${r.name}:${r.trees.length}`;
    case HomeRowKind.Space: return r.tree ? `tree:${r.space.tree}` : `space:${r.space.name}`;
    case HomeRowKind.Closed: return `closed:${r.count}`;
    default: return `agent:${r.row.pane}`;
  }
});

describe("one project", () => {
  test("stands where its first checkout was, the main one on top, and never across machines", () => {
    expect(projectsOf(all).map((g) => g.map((w) => w.id))).toEqual([["a:3", "a:1"], ["a:2"], ["b:1"]]);
  });

  test("has one tab, which goes to who asks, then to where you were, then to the main checkout", () => {
    const quiet = () => false;
    const chip = (here: Qid | null, last: [string, Qid][], asks: (w: QualifiedWorkspace) => boolean) =>
      projectChips(all, here, new Map(last), asks).map((c) => `${c.name}>${c.target.id}`);
    expect(chip(null, [], quiet)).toEqual(["butai>a:3", "notes>a:2", "butai>b:1"]);
    expect(chip(null, [["a:/code/butai/.git", "a:1"]], quiet)[0]).toBe("butai>a:1");
    expect(chip(null, [["a:/code/butai/.git", "a:3"]], (w) => w.id === "a:1")[0]).toBe("butai>a:1");
    expect(chip("a:3", [], (w) => w.id === "a:1")[0]).toBe("butai>a:3");
  });

  test("a worktree alone goes by its project, unless it was named", () => {
    expect(projectName(all[0]!)).toBe("butai");
    expect(projectName({ ...all[0]!, name: "the folding one" })).toBe("the folding one");
    expect(projectName({ ...all[0]!, name: "x", cwd: "C:\\code\\x" })).toBe("butai");
  });
});

describe("BOOTH", () => {
  test("lists a project's worktrees under it, and the ones that are not open", () => {
    expect(shape(fleet(all).rows)).toEqual([
      "machine:a", "project:butai:2", "tree:main", "agent:a:3", "agent:a:4", "tree:fold", "agent:a:1", "closed:2",
      "space:notes", "agent:a:2", "machine:b", "space:butai",
    ]);
  });

  test("one checkout open is a plain project that still says there are more", () => {
    expect(shape(fleet([all[2]!]).rows)).toEqual(["machine:a", "space:butai", "agent:a:3", "agent:a:4", "closed:2", "machine:b"]);
    const shut = { ...NO_FOLDS, spaces: new Set<Qid>(["a:3"]) };
    expect(shape(fleet([all[2]!], shut).rows)).toEqual(["machine:a", "space:butai", "machine:b"]);
  });

  test("folding the project hides its worktrees, and fold-all brings them back as rows", () => {
    const shut = { ...NO_FOLDS, projects: new Set(["a:/code/butai/.git"]) };
    expect(shape(fleet(all, shut).rows).slice(0, 3)).toEqual(["machine:a", "project:butai:2", "space:notes"]);
    const every = toggleAllSpaces(shut, fleet(all).spaces);
    expect(shape(fleet(all, every).rows).slice(0, 5)).toEqual(["machine:a", "project:butai:2", "tree:main", "tree:fold", "closed:2"]);
  });

  test("a project row previews whoever in any of its worktrees needs you most", () => {
    const { agents, rows } = fleet(all);
    expect(agents[homePreview(rows, 1)!]!.pane).toBe("a:4");
    expect(homePreview(rows, 7)).toBeNull();
  });
});

describe("what a worktree is", () => {
  const sum = (over: object) => ({ id: 1, name: "butai", cwd: "/code/butai", ...over }) as unknown as WorkspaceSummary;
  const place = all[2]!.checkout!;

  test("comes with the summary and outlives the detail, which does not carry it", () => {
    const first = mergeWorkspaces([], [sum({ checkout: place })], "a");
    expect(first[0]!.checkout).toEqual(place);
    const { checkout: _, ...detail } = all[2]!;
    const then = applyWorkspaceDetail(first, { ...detail, id: "a:1" });
    expect(then[0]!.checkout).toEqual(place);
    expect(then[0]!.agents.length).toBe(2);
    // No longer a repository: said by the next summary.
    expect(mergeWorkspaces(then, [sum({ checkout: null })], "a")[0]!.checkout).toBeNull();
  });

  test("its note counts a half-staged file once", () => {
    const changes = { conflicted: [], unstaged: [{ path: "a" }, { path: "b" }], staged: [{ path: "a" }] };
    expect(treeNote({ changes, checkout: { ...place, ahead: 3 } })).toBe("±2 ↑3");
    expect(treeNote({ changes: null, checkout: place })).toBe("");
    expect([notOpen(2, true), notOpen(1, false), notOpen(3, false)]).toEqual([
      "2 more not open…", "1 worktree not open…", "3 worktrees not open…",
    ]);
  });
});

describe("the WORKTREE window", () => {
  const tree = (path: string, branch: string, workspace: number | null): WorktreeDto =>
    ({ path, branch, head: "d6f58581234", is_main: branch === "main", detached: false, locked: false, prunable: false, workspace });
  const t: Trees = {
    daemon: "a", project: "butai", agents: [], preferred: null,
    trees: [tree("/code/butai", "main", 1), tree("/code/butai-cpu", "cpu", null), tree("/code/butai-cpu-two", "cpu-two", 4)],
    branches: ["main", "cpu", "cpu-two", "old"],
  };
  const said = (typed: string) =>
    treeChoices(t, typed).map((c) => (c.kind === "tree" ? c.tree.branch : `${c.existing ? "check out" : "create"} ${c.branch}`));

  test("half a name finds the one that is there, and creating is the row below", () => {
    expect(said("")).toEqual(["main", "cpu", "cpu-two"]);
    expect(said("cp")).toEqual(["cpu", "cpu-two", "create cp"]);
    expect(said("cpu-two")).toEqual(["cpu-two"]);
    expect(said("old")).toEqual(["check out old"]);
  });

  test("a new one goes beside the project, on Windows too", () => {
    expect(siblingPath(t.trees, "feat/fold")).toBe("/code/butai-feat-fold");
    expect(siblingPath([tree("G:/code/butai", "main", 1)], "x")).toBe("G:/code/butai-x");
    expect(bases(t)).toEqual([{ branch: "main", ws: "a:1" }, { branch: "cpu-two", ws: "a:4" }]);
  });

  test("a name git would refuse is refused before it is asked", () => {
    for (const bad of ["my fix", "-x", "a..b", "x/", "a:b", "x.lock", "a\\b"]) expect(badBranch(bad)).not.toBeNull();
    expect(badBranch("feat/x-1")).toBeNull();
  });
});

test("the browser tab's icon is the one on butai.dev", () => {
  expect(FAVICON).toBe(readFileSync(new URL("../../assets/favicon.svg", import.meta.url), "utf8"));
});
