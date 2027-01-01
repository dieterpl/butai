//! The WORKTREE window: `w` anywhere in one of BOOTH's projects.
//!
//! One window for the two things a person means by "work on that branch": go to
//! a worktree that exists, or make one. They are one question — *which branch* —
//! and whether a checkout of it is already on disk is the answer's business and
//! not the asker's, so typing a name filters what is there and offers to create
//! what is not.

use butai_protocol::api::WorktreeDto;
use butai_protocol::SessionId;

/// A checkout a new worktree can start from: its branch, and the workspace open
/// on it, which is where `git worktree add` has to run to start from its HEAD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    pub branch: String,
    pub ws: SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeOverlay {
    pub daemon: usize,
    pub project: String,
    pub query: String,
    /// Caret, as a char index into `query`.
    pub cursor: usize,
    pub trees: Vec<WorktreeDto>,
    /// Local branches, so a name that already is one is checked out rather than
    /// created.
    pub branches: Vec<String>,
    pub sel: usize,
    /// Agents on that machine. `agent` indexes it; `None` starts nothing.
    pub agents: Vec<String>,
    pub agent: Option<usize>,
    pub bases: Vec<Base>,
    pub base: usize,
}

/// Rows of the list on screen at once.
const SHOWN: usize = 10;

/// One row under the name being typed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Choice<'a> {
    /// Make a worktree called what was typed; `existing` when that is a branch
    /// already and only the checkout is missing.
    Create {
        existing: bool,
    },
    Tree(&'a WorktreeDto),
}

/// What pressing enter asks the loop to do. Owned, because it outlives the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub daemon: usize,
    /// The workspace git runs in, which is also what a new branch starts from.
    pub base: SessionId,
    pub path: String,
    pub branch: String,
    /// `None`: it is on disk. `Some(new_branch)`: add it first.
    pub create: Option<bool>,
    /// The workspace already open on it.
    pub open: Option<SessionId>,
    pub agent: Option<String>,
}

/// What a worktree is called: its branch, or where its detached HEAD is.
pub fn tree_name(branch: Option<&str>, head: &str) -> String {
    match branch {
        Some(b) => b.to_string(),
        None => format!("at {}", head.get(..7).unwrap_or(head)),
    }
}

/// Why git would refuse `name` as a branch, or `None` when it would not.
///
/// The common ones only, so the window can say it before enter does; the daemon
/// and git still have the last word.
pub fn bad_branch(name: &str) -> Option<&'static str> {
    if name.starts_with(['-', '/', '.']) || name.ends_with(['/', '.']) || name.ends_with(".lock") {
        return Some("a branch cannot start or end like that");
    }
    let odd = |c: char| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c);
    if name.contains(odd) || name.contains("..") || name.contains("//") || name.contains("@{") {
        return Some("a branch cannot have that in its name");
    }
    None
}

impl WorktreeOverlay {
    fn name(&self) -> &str {
        self.query.trim()
    }

    pub fn choices(&self) -> Vec<Choice<'_>> {
        let q = self.name().to_lowercase();
        let named = |t: &WorktreeDto| t.branch.as_deref() == Some(self.name());
        // The exact one first: typing a whole name and pressing enter goes to
        // it, whatever else contains the same letters.
        let mut hits: Vec<&WorktreeDto> = self
            .trees
            .iter()
            .filter(|t| !t.prunable)
            .filter(|t| {
                let name = tree_name(t.branch.as_deref(), &t.head).to_lowercase();
                name.contains(&q) || folder(&t.path).to_lowercase().contains(&q)
            })
            .collect();
        hits.sort_by_key(|t| !named(t));
        let mut out: Vec<Choice<'_>> = hits.into_iter().map(Choice::Tree).collect();
        // Creating comes last: half a name and enter means the one that is
        // there, and getting that wrong leaves a branch and a folder behind.
        if !q.is_empty() && !self.trees.iter().any(named) {
            let existing = self.branches.iter().any(|b| b == self.name());
            out.push(Choice::Create { existing });
        }
        out
    }

    pub fn move_sel(&mut self, delta: isize) {
        let n = self.choices().len();
        self.sel = self.sel.saturating_add_signed(delta).min(n.saturating_sub(1));
    }

    /// No agent, then each of them, and round again.
    pub fn cycle_agent(&mut self) {
        self.agent = match self.agent {
            None if self.agents.is_empty() => None,
            None => Some(0),
            Some(i) if i + 1 < self.agents.len() => Some(i + 1),
            Some(_) => None,
        };
    }

    pub fn cycle_base(&mut self) {
        if !self.bases.is_empty() {
            self.base = (self.base + 1) % self.bases.len();
        }
    }

    pub fn insert(&mut self, c: char) {
        let at = self.byte_at(self.cursor);
        self.query.insert(at, c);
        self.cursor += 1;
        self.sel = 0;
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            let (from, to) = (self.byte_at(self.cursor - 1), self.byte_at(self.cursor));
            self.query.replace_range(from..to, "");
            self.cursor -= 1;
            self.sel = 0;
        }
    }

    pub fn move_cursor(&mut self, delta: isize) {
        self.cursor = self.cursor.saturating_add_signed(delta).min(self.query.chars().count());
    }

    fn byte_at(&self, i: usize) -> usize {
        self.query.char_indices().nth(i).map_or(self.query.len(), |(b, _)| b)
    }

    /// Where the project's own checkout is, which new ones are put beside.
    fn main_path(&self) -> &str {
        self.trees.iter().find(|t| t.is_main).or(self.trees.first()).map_or("", |t| &t.path)
    }

    /// What enter would do now, or why it cannot.
    pub fn plan(&self) -> Result<Plan, String> {
        let base = self.bases.get(self.base).ok_or("no worktree of this project is open")?;
        let agent = self.agent.and_then(|i| self.agents.get(i)).cloned();
        match self.choices().get(self.sel) {
            None => Err("type a name for the worktree".into()),
            Some(Choice::Create { existing }) => {
                let name = self.name();
                if let Some(why) = bad_branch(name) {
                    return Err(why.into());
                }
                Ok(Plan {
                    daemon: self.daemon,
                    base: base.ws,
                    path: sibling(self.main_path(), name),
                    branch: name.to_string(),
                    create: Some(!existing),
                    open: None,
                    agent,
                })
            }
            Some(Choice::Tree(t)) => Ok(Plan {
                daemon: self.daemon,
                base: base.ws,
                path: t.path.clone(),
                branch: tree_name(t.branch.as_deref(), &t.head),
                create: None,
                open: t.workspace,
                agent,
            }),
        }
    }

    /// The first choice drawn. The list scrolls inside the box, so the name
    /// above it and what enter starts below it never leave the screen.
    fn first(&self) -> usize {
        self.sel.saturating_sub(SHOWN - 1)
    }

    /// How many lines the list takes, the empty list's own line included.
    pub fn list_height(&self) -> usize {
        self.choices().len().clamp(1, SHOWN)
    }

    /// The box's lines, and which of them the cursor is on.
    pub fn lines(&self) -> (Vec<String>, Option<usize>) {
        let mut out = vec![format!("name  {}", self.query), String::new()];
        let choices = self.choices();
        let sel = (!choices.is_empty()).then_some(self.sel - self.first() + out.len());
        let from = self.bases.get(self.base).map_or("main", |b| &b.branch);
        let wide = choices
            .iter()
            .filter_map(|c| match c {
                Choice::Tree(t) => Some(tree_name(t.branch.as_deref(), &t.head).chars().count()),
                Choice::Create { .. } => None,
            })
            .max()
            .unwrap_or(0);
        for c in choices.iter().skip(self.first()).take(SHOWN) {
            out.push(match c {
                Choice::Create { existing: false } => {
                    format!("+ create {} from {from}", self.name())
                }
                Choice::Create { existing: true } => {
                    format!("+ check out branch {}", self.name())
                }
                Choice::Tree(t) => format!(
                    "  {:wide$}  {}  {}",
                    tree_name(t.branch.as_deref(), &t.head),
                    if t.workspace.is_some() { "open    " } else { "not open" },
                    folder(&t.path),
                ),
            });
        }
        if choices.is_empty() {
            out.push("type a name to create one".into());
        }
        let agent = self.agent.and_then(|i| self.agents.get(i)).map_or("none", String::as_str);
        out.push(String::new());
        out.push(format!("start  {agent}   tab changes it"));
        if self.bases.len() > 1 {
            out.push(format!("from   {from}   shift-tab changes it"));
        }
        (out, sel)
    }

    /// The choice on line `line` of [`lines`](Self::lines).
    pub fn choice_at(&self, line: usize) -> Option<usize> {
        let i = line.checked_sub(2).filter(|i| *i < SHOWN)? + self.first();
        (i < self.choices().len()).then_some(i)
    }
}

fn folder(path: &str) -> &str {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Where a new worktree goes: beside the project's own checkout, named after
/// both. A slash in the branch flattens, or it would be two folders down.
pub fn sibling(main: &str, branch: &str) -> String {
    format!("{}-{}", main.trim_end_matches('/'), branch.replace('/', "-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(path: &str, branch: &str, ws: Option<u64>) -> WorktreeDto {
        WorktreeDto {
            path: path.into(),
            branch: Some(branch.into()),
            head: "d6f58581234".into(),
            is_main: branch == "main",
            detached: false,
            locked: false,
            prunable: false,
            workspace: ws.map(SessionId),
        }
    }

    fn window(query: &str) -> WorktreeOverlay {
        WorktreeOverlay {
            daemon: 0,
            project: "butai".into(),
            query: query.into(),
            cursor: query.chars().count(),
            trees: vec![
                tree("/code/butai", "main", Some(1)),
                tree("/code/butai-cpu", "cpu", None),
                tree("/code/butai-cpu-two", "cpu-two", Some(4)),
            ],
            branches: vec!["main".into(), "cpu".into(), "cpu-two".into(), "old".into()],
            sel: 0,
            agents: vec!["claude".into(), "codex".into()],
            agent: Some(0),
            bases: vec![
                Base { branch: "main".into(), ws: SessionId(1) },
                Base { branch: "cpu-two".into(), ws: SessionId(4) },
            ],
            base: 0,
        }
    }

    #[test]
    fn a_new_name_is_created_beside_the_project() {
        let mut w = window("feat/fold");
        let p = w.plan().unwrap();
        assert_eq!((p.path.as_str(), p.create), ("/code/butai-feat-fold", Some(true)));
        assert_eq!((p.base, p.agent.as_deref()), (SessionId(1), Some("claude")));
        w.cycle_base();
        w.cycle_agent();
        w.cycle_agent();
        let p = w.plan().unwrap();
        assert_eq!((p.base, p.agent), (SessionId(4), None), "from cpu-two, starting nothing");
    }

    #[test]
    fn a_name_that_exists_goes_there_rather_than_making_a_second_one() {
        let p = window("cpu").plan().unwrap();
        assert_eq!((p.path.as_str(), p.create, p.open), ("/code/butai-cpu", None, None));
        let p = window("cpu-two").plan().unwrap();
        assert_eq!((p.create, p.open), (None, Some(SessionId(4))));
        // A branch with no checkout is checked out, not created again.
        assert_eq!(window("old").plan().unwrap().create, Some(false));
    }

    #[test]
    fn a_long_list_scrolls_between_the_name_and_what_enter_starts() {
        let mut w = window("");
        w.trees =
            (0..25).map(|i| tree(&format!("/code/b-{i}"), &format!("t{i:02}"), None)).collect();
        w.move_sel(17);
        let (lines, sel) = w.lines();
        assert!(lines[0].starts_with("name") && lines.len() <= 15, "{lines:?}");
        assert!(lines[sel.unwrap()].contains("t17"), "{lines:?}");
        assert_eq!(w.choice_at(sel.unwrap()), Some(17));
        assert_eq!(w.list_height(), 10);
    }

    /// Mutation check: list the create row first and this makes a branch `cp`.
    #[test]
    fn half_a_name_opens_the_match_and_creating_is_one_row_down() {
        let mut w = window("cp");
        assert_eq!(w.plan().unwrap().path, "/code/butai-cpu");
        w.move_sel(9);
        assert_eq!(w.plan().unwrap().create, Some(true));
    }

    #[test]
    fn a_name_git_would_refuse_is_refused_here() {
        for bad in ["my fix", "-x", "a..b", "x/", "a:b"] {
            assert!(window(bad).plan().is_err(), "{bad:?}");
        }
        assert!(window("feat/x-1").plan().is_ok());
    }

    #[test]
    fn a_click_lands_on_the_choice_it_is_over() {
        let w = window("");
        let (lines, sel) = w.lines();
        assert_eq!(sel, Some(2));
        assert!(lines[3].contains("butai-cpu"), "{lines:?}");
        assert_eq!(w.choice_at(3), Some(1));
        assert_eq!((w.choice_at(0), w.choice_at(5)), (None, None));
    }
}
