//! The workbench, drawn here.
//!
//! Tab bar, rails and footer, painted from the DTOs on `/v1/*` rather than
//! arriving as cells the daemon composed. The one thing that still crosses the
//! wire as pixels is a pane's grid, because a PTY's screen is the daemon's to
//! know — everything on this page is drawn from JSON.
//!
//! **Why the client owns layout.** The daemon cannot compute this geometry: it
//! does not know how wide we chose to make the rails, or whether we collapsed
//! them. So the stage rectangle is derived *here* and told to the daemon as the
//! pane connection's `cols`/`rows`, and the frames it sends are always exactly
//! that size.
//!
//! **Measurements and ink are separate files.** [`model`] holds the rectangles
//! and the row vocabulary — where the left rail ends, what a working agent's
//! row says — and this one turns them into cells. They were one module in
//! `butai-core` while the daemon drew a workbench too, so that two renderers
//! could not drift apart on either question. There is one renderer now, so the
//! split is about size rather than agreement, and the whole thing lives here.
//! Colour arrives as a [`Role`] and is resolved against the palette held here.

mod model;
pub use model::*;

pub mod cluster;
pub mod dialog;
pub use dialog::DialogOverlay;

pub mod help;
pub mod keyboard;
pub use help::Help;

pub mod minimap;
pub mod settings;
pub mod usage;
pub mod worktrees;
pub use settings::Settings;

// The rectangles go by `Geom` here, where `Chrome` already means the drawing.
use self::model::Chrome as Geom;
use crate::config::{DiskMode, DiskSelect, NetMode, NetSelect, RailGeom};
use crate::layout::Rect as LRect;
use crate::theme::{Palette, ThemeColor};
use crate::verbs::Verb;
use butai_protocol::api::{
    AgentDto, AgentState, ApplyTarget, BranchDto, BranchesDto, ChangesDto, CheckoutDto, DiskDto,
    DiskKind, FileChange, LogEntryDto, NetDto, NetKind, ProcessDto, RemoteDto, StackDto, StashDto,
    SysDto, WorkspaceDetail, WorkspaceSummary, WorktreeDto,
};
use butai_protocol::hunk::{FilePatch, Hunk, Origin, Patch, Selection};
use butai_protocol::{PaneId, SessionId};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Widget;
use std::collections::{BTreeMap, BTreeSet};
use tui_textarea::TextArea;
use unicode_width::UnicodeWidthStr;

use crate::syntax::{Highlighter, Lang, Token};

/// One entry in the tab bar.
///
/// Carries the daemon it came from, because the tab bar spans several: a client
/// dials each machine itself rather than asking one daemon to relay another, so
/// "which host is this" is a property of the tab rather than of the connection.
#[derive(Debug, Clone, Copy)]
pub struct Tab<'a> {
    pub summary: &'a WorkspaceSummary,
    /// Badge shown when more than one daemon is connected; `None` for the local
    /// one, which needs no qualifying.
    pub host: Option<&'a str>,
    /// False while this tab's daemon is not answering.
    ///
    /// The counts on the chip — the `!` that says something is waiting for you —
    /// are then as old as the link, and a chip that goes on demanding attention
    /// on behalf of a machine that is not there is the most expensive kind of
    /// stale: it sends you to a workspace to find out why.
    pub live: bool,
    /// What the chip is called: the project. One chip stands for all of a
    /// project's open worktrees, and which one you are in is the footer's to say.
    pub name: &'a str,
    /// Somebody in what this chip stands for is waiting for you.
    pub asks: bool,
    /// And somebody finished and has not been read.
    pub unread: bool,
}

impl<'a> Tab<'a> {
    /// A chip for one workspace. A worktree is called by its project unless it
    /// was given a name of its own.
    pub fn new(summary: &'a WorkspaceSummary, host: Option<&'a str>, live: bool) -> Self {
        let folder = summary.cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next();
        let name = match &summary.checkout {
            Some(c) if !c.is_main && folder == Some(summary.name.as_str()) => &c.project,
            _ => &summary.name,
        };
        Tab {
            summary,
            host,
            live,
            name,
            asks: summary.waiting > 0 || summary.questions > 0,
            unread: summary.unread > 0,
        }
    }
}

/// One row of the ALL AGENTS panel: an agent, and where it lives.
///
/// The panel is cross-workspace by definition — it is the answer to "is anything
/// waiting for me anywhere" — so it cannot be drawn from the active
/// `WorkspaceDetail` alone.
#[derive(Debug, Clone, Copy)]
pub struct AllAgentRow<'a> {
    pub workspace: &'a str,
    /// The workspace's id on its own daemon — what a route acting on this agent
    /// needs.
    ///
    /// The name is what the row *says*; this is what it *is*. Two machines
    /// routinely have a project of the same name open, and one machine may have
    /// two — so anything that goes back to the daemon (going there, ending it)
    /// resolves through the id, and the name is left to the drawing.
    pub workspace_id: SessionId,
    pub agent: &'a AgentDto,
    /// The daemon it is on, when more than one is connected.
    pub host: Option<&'a str>,
    /// Index into `daemons`, always set — unlike [`host`](Self::host), which is
    /// `None` on a single-daemon client because there is nothing to qualify.
    ///
    /// BOOTH needs the index rather than the label: it groups by machine, points
    /// the stage at the selected agent's *own* daemon, and looks that machine's
    /// telemetry up by position. A label cannot do any of the three, and two
    /// daemons are allowed to have none.
    pub daemon: usize,
}

/// One connected daemon, for the BOOTH page's compute column.
///
/// The telemetry is borrowed from that daemon's own state rather than merged:
/// `SysDto` describes a machine, and averaging four machines' CPU produces a
/// number that is true of nothing.
#[derive(Debug, Clone, Copy)]
pub struct MachineRow<'a> {
    /// What to call it. `local` for the daemon with no host badge.
    pub label: &'a str,
    pub sys: &'a SysDto,
    /// Agents this machine is running, across all of its workspaces.
    pub agents: usize,
    /// False while this machine's event stream is down. Its gauges and its
    /// agent count are then the last ones it sent, so they are drawn faint —
    /// a machine that went away must not keep reporting 4% CPU as though it
    /// were still measuring it.
    pub live: bool,
}

/// A stage whose pane connection has dropped, and what to say about it.
///
/// **The cells behind the notice are kept, not cleared.** Dropping them was the
/// old behaviour and it drew a black rectangle, which says "there is nothing
/// here" — the one thing that is not true. The program is still running on the
/// far machine; it is this client that stopped hearing about it. So the last
/// frame stays, dimmed to say it is a photograph, and the notice over it says
/// whose photograph and how old.
#[derive(Debug, Clone, Copy)]
pub struct StageDown<'a> {
    /// What to call the machine that went away. `None` for the local daemon,
    /// which is named "the daemon" rather than by a host that does not exist.
    pub host: Option<&'a str>,
    /// Whole seconds since the connection dropped. The age is the difference
    /// between "a daemon is restarting" and "that machine is not coming back
    /// without you doing something", and only the client can measure it.
    pub secs: u64,
    /// Whether there are any cells under the notice. False when the stage was
    /// opened while the machine was already down, where there is no photograph
    /// to explain and the line about one would be a lie.
    pub has_frame: bool,
}

/// One workspace on one machine, for BOOTH's fleet.
///
/// **Including the ones with nothing running in them.** The fleet used to be
/// built by walking the agent list and emitting a header whenever the workspace
/// changed, which meant a project with no agents produced no rows at all — so
/// the one page listing every project on every machine could not show you the
/// projects you had not started anything in, which are exactly the ones you
/// want to start something in.
#[derive(Debug, Clone, Copy)]
pub struct SpaceRow<'a> {
    pub name: &'a str,
    /// Its id on its own daemon. What going there and spawning into it both
    /// need: two machines routinely have a project of the same name open, so
    /// the name is left to the drawing and this is what anything acting on it
    /// resolves through — the same split [`AllAgentRow`] already makes.
    pub id: SessionId,
    /// The folder it is, which is what a fold on it is kept by.
    pub cwd: &'a str,
    pub daemon: usize,
    /// This project's agents, as a window onto the fleet list.
    ///
    /// A slice rather than a count because project previews rank these agents.
    /// `all_agent_rows` walks daemons and then tabs in the order this list is
    /// built in, so one project's agents are contiguous in it and this borrows
    /// rather than copies.
    pub agents: &'a [AllAgentRow<'a>],
    /// Where those agents start in the fleet list — what an agent row's `sel`
    /// is counted from.
    pub first: usize,
    /// The agent `a` starts here: the project's own `[agents] autostart`, then
    /// the client's pin. `None` when neither names one and the picker is the
    /// answer.
    pub preferred: Option<&'a str>,
    /// Its chip's index in the flattened tab bar.
    ///
    /// Carried rather than looked up, because going to a project and opening
    /// its menu both need it and both would otherwise search the tab list by
    /// id — the search this row already did. It is sound because the fleet and
    /// the tab bar are built by walking daemons and then tabs in one order, so
    /// this is that walk's running count.
    pub tab: usize,
    /// Which checkout of which repository it is. `None` draws it as a project
    /// of its own, which is what a daemon that never says gets.
    pub checkout: Option<&'a CheckoutDto>,
    /// Changed files in it.
    pub changes: usize,
}

impl SpaceRow<'_> {
    /// Its name among its project's worktrees: the branch.
    pub fn tree_name(&self) -> String {
        match self.checkout {
            Some(c) => worktrees::tree_name(c.branch.as_deref(), &c.head),
            None => self.name.to_string(),
        }
    }

    fn is_main(&self) -> bool {
        self.checkout.is_some_and(|c| c.is_main)
    }
}

/// A row of the BOOTH page's fleet column.
///
/// Headers are in the same list as agents so the painter and the hit-test walk
/// one sequence and cannot disagree about which y is which row — the bug that
/// every "draw it twice" list eventually has. It is also why folding lives in
/// this list rather than in the drawing: a folded row is *absent* here, so
/// nothing downstream needs to know it exists.
#[derive(Debug, Clone, Copy)]
pub enum BoothRow<'a> {
    Machine {
        label: &'a str,
        agents: usize,
        daemon: usize,
        /// Its projects are hidden.
        folded: bool,
    },
    Space {
        space: SpaceRow<'a>,
        /// The machine it is on, so a fold key and a route can be built from
        /// the row without going back to the machine list for the label.
        machine: &'a str,
        /// Its agent rows are hidden.
        folded: bool,
        /// It is one worktree of the [`Project`](Self::Project) above it, and
        /// is drawn one step in under its branch's name.
        tree: bool,
    },
    /// A repository with more than one checkout open. One with a single
    /// checkout has no row of this kind: its [`Space`](Self::Space) is the
    /// project, and nothing about it changes until there is a second.
    Project {
        /// Its main checkout, or the first open one: what `+` and `↗` act on.
        space: SpaceRow<'a>,
        machine: &'a str,
        /// How many of its checkouts are open.
        trees: usize,
        /// Its worktrees are hidden.
        folded: bool,
        /// The loudest thing any agent in it has to say.
        news: FleetNews,
        /// The agent the stage shows for it, as an index into the fleet list.
        preview: Option<usize>,
    },
    /// The worktrees of the project above that are on disk and not open.
    /// `tree` is set when it has open ones too, listed right above.
    Closed { space: SpaceRow<'a>, machine: &'a str, count: usize, tree: bool },
    /// `sel` is the row's index in the *fleet list* — what
    /// [`fleet_route`](crate::workbench) resolves.
    /// The cursor counts rows of this list, not agents; see [`View::booth_sel`].
    ///
    /// `depth` is how many agents it is under: a subagent sits one step in from
    /// the agent that spawned it, and its own helpers one more. `trail` has bit
    /// `n` set when the ancestor at level `n` was the last of its siblings (so
    /// no `│` is drawn through that column) and `last` says the same of the row
    /// itself — together everything [`agent_branch`] needs.
    /// `tree` is set under a worktree, which puts it one more step in.
    Agent { row: AllAgentRow<'a>, sel: usize, depth: u16, trail: u32, last: bool, tree: bool },
}

impl BoothRow<'_> {
    /// How many steps in from its machine the row sits.
    fn level(&self) -> usize {
        match self {
            BoothRow::Machine { .. } => 0,
            BoothRow::Project { .. } => 1,
            BoothRow::Space { tree, .. } => 1 + usize::from(*tree),
            BoothRow::Closed { .. } => 2,
            BoothRow::Agent { tree, .. } => 2 + usize::from(*tree),
        }
    }
}

/// Everything one paint reads.
///
/// A struct rather than eight positional arguments: the list had already grown
/// past the point where a call site said what it was passing, and the panel
/// below adds another.
pub struct Scene<'a> {
    pub tabs: &'a [Tab<'a>],
    /// How many daemons this client is connected to, counting the local one.
    ///
    /// Not derivable from `tabs`: a machine that is connected but has no
    /// workspaces open contributes no chip, and that is exactly the machine you
    /// most want to know is there before you open something on it.
    pub daemons: usize,
    /// The workspace behind the active tab, if its detail has arrived.
    pub workspace: Option<&'a WorkspaceDetail>,
    pub system: &'a SysDto,
    /// Every agent on every connected daemon, for the ALL AGENTS panel and for
    /// the BOOTH page's fleet column — the same list at two sizes.
    pub all_agents: &'a [AllAgentRow<'a>],
    /// Every workspace open on every connected daemon, for BOOTH's fleet.
    ///
    /// Beside `all_agents` rather than derived from it, because the fleet lists
    /// the projects with nothing running in them too — and those are exactly the
    /// ones the agent list cannot name. Empty on every other page.
    pub spaces: &'a [SpaceRow<'a>],
    /// Every connected daemon and its telemetry, for the BOOTH page's compute
    /// column. Empty on every other page, which asks only `system` and only
    /// about the active tab's machine.
    pub machines: &'a [MachineRow<'a>],
    /// The Files page's contents, when it is the page showing.
    pub files: Option<&'a Files>,
    /// The Docs page's contents — the same shape, filtered to markdown.
    pub docs: Option<&'a Files>,
    /// The diff on the stage, when it is the page showing.
    pub diff: Option<&'a DiffView>,
    /// The Docker page's cursor, when it is the page showing.
    pub docker: Option<&'a Docker>,
    /// The GIT page's refs, history and open commit.
    pub git: Option<&'a Git>,
    /// The SETTINGS page's cursor and the lists it loaded.
    pub settings: Option<&'a Settings>,
    /// The HELP page's topic and reading position. Its text is compiled in, so
    /// unlike every other page here there is nothing to load.
    pub help: Option<&'a Help>,
    /// The USAGE page's roster, and the badge on that page's row of the spaces
    /// menu. Nothing else reads it: the tab bar carried a badge from here for a
    /// while, and does not any more.
    pub usage: Option<&'a usage::Usage>,
    /// Set while the staged pane's connection is down. `None` covers both a
    /// live stage and an empty one: nothing staged is not a failure and must
    /// not be dressed as one.
    pub stage_down: Option<StageDown<'a>>,
}

impl<'a> Scene<'a> {
    /// The workbench with no page contents. Each page fills in its own field
    /// with struct-update syntax, so adding a page does not touch every caller.
    pub fn new(tabs: &'a [Tab<'a>], system: &'a SysDto) -> Self {
        Self {
            tabs,
            daemons: 1,
            workspace: None,
            system,
            all_agents: &[],
            spaces: &[],
            machines: &[],
            files: None,
            docs: None,
            diff: None,
            docker: None,
            git: None,
            settings: None,
            help: None,
            usage: None,
            stage_down: None,
        }
    }
}

/// Which full-screen view of a workspace is showing.
///
/// The stage and the Files page share the middle of the screen; the rails and
/// the tab bar do not move between them, which is the fixed-chrome promise the
/// whole interface rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Page {
    /// Every agent on every connected daemon, the selected one's screen, and
    /// what each machine is doing to itself.
    ///
    /// The only page that spans daemons. The rest are *about a workspace* and
    /// resolve through `active_daemon`, which is why they can stay scoped to one
    /// machine and this one cannot: a file tree merged across four hosts is a
    /// tree where two `src/main.rs` rows are different files.
    ///
    /// **Named for the control booth**, the room at the back of the house the
    /// show is run from: you watch the whole stage from it, the standby board
    /// tells you which department is holding for a go, and you can key into any
    /// one channel without being in the scene. That is this page's three
    /// columns — [`booth_rows`]'s fleet, a live pane you can type into, and the
    /// machines' compute summaries.
    ///
    /// It was `home`, which named a position rather than a thing and named the
    /// wrong one: [`Page::Agents`] is `Default`, nothing falls back here, and
    /// the only ways in are `alt-0`, the chip and `alt-w`. A word meaning "where
    /// you land" on the one page you never land on is worse than a vague name.
    /// The same objection that retired `work` — see [`Page::Agents`].
    Booth,
    /// This workspace's agents and processes, its changes, and the pane on the
    /// stage — the page the rails belong to.
    ///
    /// Named for the rail that dominates it, the way `files`, `docker` and
    /// `docs` are named for what is on them. It was `work`, which named nothing:
    /// every page is work. Not to be confused with [`Focus::Agents`], which is
    /// the cursor being *in* that rail — this is the page the rail is on, and
    /// you can be on this page with the cursor anywhere.
    #[default]
    Agents,
    Files,
    /// A unified diff of what the CHANGES cursor named.
    Diff,
    /// The repository itself: its branches, worktrees, stashes and tags beside
    /// a commit graph, with whatever the cursor names shown as a diff.
    ///
    /// **Not a second CHANGES rail, and the difference is the whole design.**
    /// CHANGES is the working tree *right now* — what I changed, stage it,
    /// commit it — and it stays on the AGENTS page beside the agents doing the
    /// changing. This page is the repository *over time and across branches*,
    /// which is a different question and one nothing else on screen answers.
    /// The same split PROCESSES and [`Page::Docker`] already make.
    ///
    /// It follows from that split that nothing here mutates on `Enter`.
    /// `Enter` reads — it scopes the graph, or loads a diff. Checkout, merge
    /// and delete are lettered verbs, exactly as `enter follow` sits beside
    /// `r restart` on the Docker page.
    Git,
    Docker,
    /// The Files page filtered to markdown: a project's own writing, without
    /// the code it is about.
    Docs,
    /// This client's own configuration: its palette, its rails, the agent `a`
    /// spawns, the machines it dials.
    ///
    /// **A page rather than a modal**, for the reason a modal is right for one
    /// question whose whole answer fits on screen and wrong for seven groups of
    /// them. Choosing a palette in particular cannot be done in a box: the only
    /// way to judge one is to see what it does to a screen, and the room to
    /// show that beside the list is exactly what a page has and a modal does
    /// not.
    ///
    /// **Deliberately absent from [`Page::ORDER`]**, for the same reason
    /// [`Page::Booth`] is: that list is the views *of one workspace*, which is
    /// what makes it a list you can walk with one pair of keys. This is about
    /// the client, not the project, so `alt-,` / `alt-.` walk past it and it is
    /// reached from `[settings]` in the footer or `alt-s` — a peer of the
    /// workbench's own controls rather than an entry in a menu of views.
    ///
    /// Settings are per client, and that is correct: the daemon renders no
    /// chrome, so it has no palette and no keymap to hold. The Mac app and this
    /// one do not share a theme any more than they share a font.
    Settings,
    /// butai's own reference: how to get around, what the rails hold, every key.
    ///
    /// **A page for the reason SETTINGS is one, arrived at the same way.** It
    /// was a modal that scrolled without saying so, and then it was the DOCS
    /// page — `?` pointed the file rail at a `butai://reference` folder and
    /// opened a topic in the file viewer, so a press on help rearranged the
    /// file screen into something that was not files. Both failures are the
    /// same failure: the reference was borrowing a surface that belonged to
    /// something else, and inherited that surface's questions (which directory
    /// is this, what is `..`, can I save it).
    ///
    /// Absent from [`Page::ORDER`] on SETTINGS's terms — it is about the
    /// program rather than about a workspace — so it is entered and left rather
    /// than cycled, and it remembers where it was entered from.
    Help,
    /// Disabled account-usage view. Kept internally for now, but absent from
    /// navigation, key bindings and saved workspace views until it is reliable.
    Usage,
}

impl Page {
    /// Left-to-right order of the space buttons, and the order `alt-,` /
    /// `alt-.` cycle in.
    ///
    /// Work (terminals and agents) → Files (code) → Docker (running services) →
    /// Docs (reference).
    ///
    /// **`Booth` is deliberately absent**, and this is the list's whole shape.
    /// Every page here is a way of looking at *one workspace*, which is what
    /// makes them a list you can walk with one pair of keys. BOOTH is not: it is
    /// the surface that spans daemons, so it is a peer of the workspace chips
    /// rather than an entry in a list of views, and it lives on the tab bar
    /// beside them ([`tabbar_booth_span`]). Putting it in this list put the
    /// widest question in the product inside a menu of the narrowest ones.
    ///
    /// It is also deliberately not [`Default`]: landing somewhere new is a
    /// change to every existing session's first screen, and that is the user's
    /// call, not this list's.
    ///
    /// **`Diff` is deliberately absent.** A diff is not a place, it is what is
    /// on the stage: `f73e59d`'s `open_diff` set `ws.stage` to the diff pane and
    /// said so — *"Diff takes the stage; focus stays on the changes rail"* — and
    /// staging anything else replaced it. Giving it a button made it a space
    /// between `files` and `docker`, which reads as somewhere you navigate to
    /// rather than something you are looking at, and it is why clicking a shell
    /// while a diff was open appeared to do nothing.
    ///
    /// [`Page::Diff`] still exists, because the client does draw the diff in the
    /// stage's place. It is reached from the CHANGES rail and left by staging
    /// anything, which is the behaviour it always had.
    pub const ORDER: [Page; 5] = [Page::Agents, Page::Files, Page::Git, Page::Docker, Page::Docs];

    /// Short lowercase label on the space button.
    pub fn label(self) -> &'static str {
        match self {
            Page::Booth => "booth",
            Page::Agents => "agents",
            Page::Files => "files",
            Page::Diff => "diff",
            Page::Git => "git",
            Page::Docker => "docker",
            Page::Docs => "docs",
            Page::Settings => "settings",
            Page::Help => "help",
            Page::Usage => "usage",
        }
    }

    /// The space a written word names, or `None` for anything else.
    ///
    /// The inverse of [`label`](Self::label), and built *out of* it rather than
    /// beside it: a second table of the same ten words is a second table to get
    /// wrong, and the failure would be silent — a view saved under a name
    /// nothing reads back.
    ///
    /// **Scoped to [`ORDER`](Self::ORDER), which is the whole of how `[views]`
    /// stays honest.** That table remembers which page a *workspace* was last
    /// on, so the only names it can mean are the ones that are views of one.
    /// BOOTH, SETTINGS and HELP are not among them and are not names this can
    /// return: a hand-written `"local:/srv/x" = "settings"` reads as a word this
    /// build does not know and is ignored, exactly as a page name from a newer
    /// butai is. Neither is DIFF, which is what is *on* the stage rather than
    /// somewhere you navigate to — see the note on `ORDER`.
    pub fn space_named(name: &str) -> Option<Page> {
        Page::ORDER.iter().copied().find(|p| p.label() == name)
    }

    fn order_index(self) -> usize {
        Page::ORDER.iter().position(|p| *p == self).unwrap_or(0)
    }

    pub fn next(self) -> Page {
        Page::ORDER[(self.order_index() + 1) % Page::ORDER.len()]
    }

    pub fn prev(self) -> Page {
        Page::ORDER[(self.order_index() + Page::ORDER.len() - 1) % Page::ORDER.len()]
    }

    /// Whether this page owns the middle of the screen with a list and a body
    /// — the two that share [`draw_files_page`].
    pub fn is_tree(self) -> bool {
        matches!(self, Page::Files | Page::Docs)
    }

    /// Whether this page is one of the *spaces* — a view of the workspace you
    /// are in, and so a row in the tab bar's spaces menu.
    ///
    /// Everywhere but BOOTH, SETTINGS and HELP. None of the three is a page
    /// *about* a workspace — one spans daemons, one is about this client, one is
    /// the reference — so all three are peers of the workspace tabs rather than
    /// entries in a list of views. You leave them the way you arrived: the tab
    /// bar, which never moves.
    ///
    /// The menu's trigger says `views` rather than a page name while one of them
    /// is up, so the control never claims you are in a space you are not.
    pub fn is_space(self) -> bool {
        Page::ORDER.contains(&self)
    }

    /// Whether this page takes the whole band between the tab bar and the
    /// footer, rather than sitting on the stage between the rails.
    ///
    /// The test is what the page is *about*. WORK is about the agents and the
    /// changes, so the rails describing them are the page. A file, a container's
    /// logs and a rendered document are about none of that, and the rails beside
    /// them were answering a question nobody asked while the body they crowded
    /// got less width than the two of them put together.
    ///
    /// DIFF stays on the stage deliberately: it is what is *on* the stage rather
    /// than somewhere you navigate to, and the CHANGES rail beside it is how you
    /// walk to the next file.
    pub fn owns_full_width(self) -> bool {
        matches!(
            self,
            Page::Booth
                | Page::Files
                | Page::Docs
                | Page::Docker
                | Page::Git
                | Page::Settings
                | Page::Help
                | Page::Usage
        )
    }

    /// Whether this page draws the pane a keystroke may be typed into.
    ///
    /// WORK and BOOTH. Every other page puts something of its own where the
    /// stage was — a tree, a graph, a diff, a form — and none of those is a
    /// terminal. [`Focus::Stage`] still occurs on them (the GIT page spends it
    /// on the COMMIT body), so a key the page itself does not consume has to
    /// stop rather than reach a pane: forwarding it typed into a shell that was
    /// not on screen, and on the GIT page that meant `enter`, `r` and `g` ran
    /// as blind shell commands instead of as the page's own verbs.
    ///
    /// **BOOTH is the exception to [`owns_full_width`](Self::owns_full_width),
    /// and it is a real one rather than a hedge.** The other full-width pages
    /// replaced the stage; BOOTH re-carves one in the middle of the band it took
    /// — [`booth_columns`] hands it a rectangle, [`stage_rect`] is already
    /// telling the daemon to size the pane to it, and a click in it already
    /// lands on [`Focus::Stage`] and forwards the mouse. Only the keyboard
    /// stopped, which made the middle column a screen you could point at and
    /// scroll and click and not type into — and the keys did not stop harmlessly
    /// either, they fell through to the global table, so `q` on a preview
    /// detached the client.
    pub fn draws_stage(self) -> bool {
        matches!(self, Page::Agents | Page::Booth)
    }
}

/// Whether a tree entry belongs on the Docs page.
///
/// Markdown and READMEs, plus every directory except the two that are only ever
/// full of build output.
///
/// **This used to be the definition, and the filter used to run here.** It is
/// the daemon's now — `?filter=docs` on the tree route — because the `●`
/// markers are decided there, over the whole change set, and a page that
/// filtered the rows afterwards kept directories marked for files it had just
/// dropped. Re-exported rather than deleted so there is still one name for the
/// rule in this crate, and exactly one body behind it.
pub use butai_protocol::api::is_doc;

/// The Docker page's own state: where the cursor is, and which container's logs
/// are being followed.
///
/// The logs are a *process pane* — the client asks the daemon to run
/// `docker logs -f` and then streams that pane like any other. There is no
/// docker-logs message on the wire and there does not need to be one: following
/// a log is running a program and watching its output, which the protocol has
/// always been able to express. It is how the Mac client does it too.
#[derive(Debug, Clone, Default)]
pub struct Docker {
    pub sel: usize,
    /// The pane running `docker logs -f`, once one has been started.
    pub logs: Option<PaneId>,
    /// What that pane is following, for the box title.
    pub following: Option<String>,
}

impl Docker {
    pub fn move_sel(&mut self, delta: isize, len: usize) {
        if len == 0 {
            self.sel = 0;
            return;
        }
        let next = self.sel as isize + delta;
        self.sel = next.clamp(0, len as isize - 1) as usize;
    }
}

/// What the GIT page's history is a history *of*.
///
/// Held rather than recomputed because it is what the next page of log is
/// fetched with, and because the box title says it: a graph scoped to one
/// branch and one scoped to everything look alike until you read the header.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GitScope {
    /// Every branch, tag and remote — `?all=1`. The default, because the page
    /// exists to show the branches you are *not* on.
    #[default]
    Everything,
    /// One ref, by name — `?rev=`.
    Ref(String),
}

impl GitScope {
    /// The query string this scope walks with, `?`-less.
    ///
    /// One function so the fetch and the title cannot disagree about what is
    /// being shown, the same reason [`staged_pane`] exists.
    pub fn query(&self) -> String {
        match self {
            GitScope::Everything => "all=1".into(),
            GitScope::Ref(name) => format!("rev={}", crate::workbench::urlencode(name)),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            GitScope::Everything => "all refs",
            GitScope::Ref(name) => name,
        }
    }
}

/// Everything the GIT page draws, and where its two cursors are.
///
/// The DTOs are held whole rather than flattened into rows: `ref_rows` builds
/// the flat list on demand, so there is exactly one place that decides what the
/// rail contains and the cursor can never index a list that was built
/// differently — the discipline [`change_rows`] set.
#[derive(Debug, Clone, Default)]
pub struct Git {
    pub branches: Option<BranchesDto>,
    pub tags: Vec<String>,
    pub stashes: Vec<StashDto>,
    pub remotes: Vec<RemoteDto>,
    pub worktrees: Vec<WorktreeDto>,
    /// One page of history, newest first, in topological order.
    pub log: Vec<LogEntryDto>,
    /// Another page exists after this one.
    pub more: bool,
    pub scope: GitScope,
    pub refs_sel: usize,
    pub hist_sel: usize,
    /// The commit on the right, once one has been opened.
    pub body: Option<DiffView>,
    /// Set while a fetch is in flight, so the page says "loading" instead of
    /// "this repository has no branches".
    pub loaded: bool,
}

/// One row of the REFS list, headings included.
///
/// Flat with headings in it, and *the same list* is what the cursor walks and
/// what `Enter` reads — see [`change_rows`], which is where this pattern and
/// the reason for it were written down.
#[derive(Debug, Clone, PartialEq)]
pub enum RefRow<'a> {
    Header(&'a str),
    /// The uncommitted work: a summary row, and the head of the section the
    /// files below it belong to.
    WorkingTree {
        dirty: usize,
    },
    /// One changed file, on whichever side of the index it sits.
    ///
    /// The same [`ChangeRow`] the CHANGES rail draws, deliberately: the rail
    /// keeps every verb it had, and this page shows the same rows under the same
    /// headings so that "stage this file" is one gesture wherever you meet it. A
    /// second row model for the same eight fields is two things that drift.
    Change(ChangeRow<'a>),
    Branch {
        entry: &'a BranchDto,
        current: bool,
        /// The worktree this branch is checked out in, when it is not this one
        /// — cross-referenced from [`Git::worktrees`] rather than asked for,
        /// because the daemon already answers it once.
        elsewhere: Option<&'a str>,
    },
    Remote {
        name: &'a str,
        url: &'a str,
    },
    Tag(&'a str),
    Stash(&'a StashDto),
    Worktree {
        dto: &'a WorktreeDto,
        /// This is the checkout the page is looking at.
        here: bool,
    },
}

/// Lay the REFS list out as rows, in the order they are drawn.
///
/// `here` is the workspace this page belongs to, so the checkout it is open on
/// can be marked rather than offered as somewhere to go. An id and not a path
/// on purpose: `git worktree list` reports libgit2's canonical spelling
/// (`/private/var/…`) while a workspace's cwd is whatever the client passed in
/// (`/var/…`), so comparing the two as strings answers "not here" for the very
/// checkout you are standing in — which then offers `x remove` on it, the row
/// that only ever errors. `WorktreeDto.workspace` is the daemon answering the
/// same question exactly, which is what that field is for.
pub fn ref_rows<'a>(
    git: &'a Git,
    changes: Option<&'a ChangesDto>,
    here: Option<SessionId>,
) -> Vec<RefRow<'a>> {
    let mut rows = Vec::new();

    // The working tree leads, and it is the only part of this list that is about
    // *now*. It used to be a single row whose `Enter` sent you to the CHANGES
    // rail; the files are here as well now, with the rail's own verbs on them,
    // so staging is something you can do on the page where you are reading the
    // diff rather than somewhere you have to be sent.
    //
    // The rail is untouched by this — it is still where staging lives while an
    // agent is working, and it keeps every verb it had. These are the same
    // `ChangeRow`s under the same headings, which is what stops the two being
    // two products.
    if let Some(c) = changes {
        let dirty = c.staged.len() + c.unstaged.len() + c.conflicted.len();
        rows.push(RefRow::WorkingTree { dirty });
        // A heading is held back until something turns up under it. The rail's
        // `Commits` section is dropped here — the whole log is in the box
        // directly below, so those would be the same commits twice, ten rows
        // apart — and emitting its heading anyway left a `Commits` label over
        // nothing, which is a row the cursor can land on that says nothing.
        let mut pending: Option<&str> = None;
        for row in change_rows(c) {
            match row {
                ChangeRow::Header(name) => pending = Some(name),
                ChangeRow::Commit { .. } => {}
                file => {
                    if let Some(name) = pending.take() {
                        rows.push(RefRow::Header(name));
                    }
                    rows.push(RefRow::Change(file));
                }
            }
        }
    }

    let current = git.branches.as_ref().and_then(|b| b.current.as_deref());
    let entries = git.branches.as_ref().map(|b| b.entries.as_slice()).unwrap_or(&[]);

    let locals: Vec<&BranchDto> = entries.iter().filter(|e| !e.remote).collect();
    if !locals.is_empty() {
        rows.push(RefRow::Header("Branches"));
        for entry in locals {
            // A branch checked out in another worktree cannot be checked out
            // here, so the row says where it went instead of offering a verb
            // that would fail.
            let elsewhere = git
                .worktrees
                .iter()
                .find(|w| {
                    w.branch.as_deref() == Some(entry.name.as_str())
                        && !(here.is_some() && w.workspace == here)
                })
                .map(|w| w.path.as_str());
            rows.push(RefRow::Branch {
                entry,
                current: Some(entry.name.as_str()) == current,
                elsewhere,
            });
        }
    }

    let remotes: Vec<&BranchDto> = entries.iter().filter(|e| e.remote).collect();
    if !remotes.is_empty() {
        rows.push(RefRow::Header("Remote branches"));
        rows.extend(remotes.into_iter().map(|entry| RefRow::Branch {
            entry,
            current: false,
            elsewhere: None,
        }));
    }
    if !git.remotes.is_empty() {
        rows.push(RefRow::Header("Remotes"));
        rows.extend(git.remotes.iter().map(|r| RefRow::Remote { name: &r.name, url: &r.url }));
    }
    if !git.tags.is_empty() {
        rows.push(RefRow::Header("Tags"));
        rows.extend(git.tags.iter().map(|t| RefRow::Tag(t)));
    }
    if !git.stashes.is_empty() {
        rows.push(RefRow::Header("Stashes"));
        rows.extend(git.stashes.iter().map(RefRow::Stash));
    }
    // One worktree is just "this repository"; the section earns its rows only
    // once there is somewhere else to go.
    if git.worktrees.len() > 1 {
        rows.push(RefRow::Header("Worktrees"));
        rows.extend(
            git.worktrees
                .iter()
                .map(|dto| RefRow::Worktree { dto, here: here.is_some() && dto.workspace == here }),
        );
    }
    rows
}

/// Which kind of row a REFS index names, in the verb table's vocabulary.
///
/// The table keys off *what is selected* — the whole point of it. A branch
/// already checked out somewhere else must not be offered `c checkout`, because
/// git refuses to check one out twice and the row would be advertising a
/// failure.
pub fn ref_row_kind(rows: &[RefRow<'_>], sel: usize) -> crate::verbs::GitRow {
    use crate::verbs::GitRow;
    match rows.get(sel) {
        Some(RefRow::WorkingTree { .. }) => GitRow::WorkingTree,
        Some(RefRow::Change(ChangeRow::Conflicted { .. })) => GitRow::ChangeConflicted,
        Some(RefRow::Change(ChangeRow::File { staged: true, .. })) => GitRow::ChangeStaged,
        Some(RefRow::Change(ChangeRow::File { staged: false, .. })) => GitRow::ChangeUnstaged,
        // A heading or a commit cannot reach here — `ref_rows` unwraps the one
        // and drops the other — but the match has to be total, and a row with no
        // verbs is the honest answer for anything that ever does.
        Some(RefRow::Change(_)) => GitRow::None,
        Some(RefRow::Branch { entry, current, elsewhere }) => {
            if *current {
                GitRow::CurrentBranch
            } else if elsewhere.is_some() {
                GitRow::BranchElsewhere
            } else if entry.remote {
                GitRow::RemoteBranch
            } else {
                GitRow::Branch
            }
        }
        Some(RefRow::Remote { .. }) => GitRow::Remote,
        Some(RefRow::Tag(_)) => GitRow::Tag,
        Some(RefRow::Stash(_)) => GitRow::Stash,
        Some(RefRow::Worktree { here: true, .. }) => GitRow::ThisWorktree,
        Some(RefRow::Worktree { .. }) => GitRow::Worktree,
        Some(RefRow::Header(_)) | None => GitRow::None,
    }
}

/// How a GIT list box splits between its rows and its verb footer.
///
/// Both the drawing and the hit test go through this, so a click on a verb
/// cannot land on the row above it — the rule [`changes_split`] already sets.
pub fn git_split(rows: LRect, verbs: &[Verb]) -> (u16, u16) {
    let footer = crate::verbs::rows_needed(verbs, rows.width as usize, 2) as u16;
    let footer = footer.min(rows.height.saturating_sub(1));
    (rows.height - footer, footer)
}

impl Git {
    /// Move a cursor within a list, clamped. Shared by both lists because
    /// "walk a list" is one behaviour, not two.
    pub fn move_in(sel: &mut usize, delta: isize, len: usize) {
        if len == 0 {
            *sel = 0;
            return;
        }
        *sel = (*sel as isize + delta).clamp(0, len as isize - 1) as usize;
    }

    /// The commit the HISTORY cursor is on.
    pub fn commit(&self) -> Option<&LogEntryDto> {
        self.log.get(self.hist_sel)
    }
}

/// A docker stack as the page shows it: the DTO, plus whether it belongs to
/// this workspace.
#[derive(Debug, Clone, Copy)]
pub struct Stack<'a> {
    pub dto: &'a StackDto,
    /// The compose project's working directory is at, under or over the
    /// workspace's cwd.
    pub mine: bool,
}

impl Stack<'_> {
    /// Whether this stack's header row has container rows under it.
    ///
    /// False for a one-container stack, whose header *is* the container — which
    /// is why that row wears a container's status dot rather than a compose
    /// project's marker. The row model and the marker both turn on this, so it
    /// is one predicate instead of `containers.len() > 1` spelled twice.
    pub fn expands(&self) -> bool {
        self.dto.containers.len() > 1
    }
}

/// The stacks this workspace's Docker page shows.
///
/// `SysDto.stacks` arrives grouped but unsorted and unfiltered — its doc says
/// so, and says the client is the one holding the workspace cwd to judge
/// "mine" against. So this is the client's half of a split the API already
/// documented, not a rule invented here.
///
/// Stopped stacks are dropped and, when anything belongs to this project,
/// everything else is: a page listing every container on the machine is a
/// machine inspector, and this is a workbench. When *nothing* matches it falls
/// back to showing them all, so the page is never mysteriously empty.
pub fn project_stacks<'a>(sys: &'a SysDto, cwd: &str) -> Vec<Stack<'a>> {
    let cwd = std::path::Path::new(cwd);
    let mut stacks: Vec<Stack<'a>> = sys
        .stacks
        .iter()
        .filter(|s| s.running > 0)
        .map(|dto| {
            let mine = !dto.workdir.is_empty() && {
                let wd = std::path::Path::new(&dto.workdir);
                cwd.starts_with(wd) || wd.starts_with(cwd)
            };
            Stack { dto, mine }
        })
        .collect();
    stacks.sort_by(|a, b| b.mine.cmp(&a.mine).then_with(|| a.dto.label.cmp(&b.dto.label)));
    if stacks.iter().any(|s| s.mine) {
        stacks.retain(|s| s.mine);
    }
    stacks
}

/// A selectable row on the Docker page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerRow<'a> {
    /// A stack header. The value indexes the stacks slice it came from.
    Stack(usize),
    Container {
        stack: usize,
        name: &'a str,
        running: bool,
    },
}

/// Flatten stacks into their rows: each header, then its containers.
///
/// A one-container stack is not expanded — its header *is* the container, and
/// listing it twice would make every standalone container two identical rows.
pub fn docker_rows<'a>(stacks: &[Stack<'a>]) -> Vec<DockerRow<'a>> {
    let mut rows = Vec::new();
    for (i, s) in stacks.iter().enumerate() {
        rows.push(DockerRow::Stack(i));
        if s.expands() {
            for c in &s.dto.containers {
                rows.push(DockerRow::Container {
                    stack: i,
                    name: &c.name,
                    running: c.state == "running",
                });
            }
        }
    }
    rows
}

/// One column of the browser: a directory, its rows, and the cursor in it.
///
/// The unit the Finder-style trail is made of. It carries its own cursor rather
/// than sharing one because that cursor is what the column to its right *is* —
/// walking back left has to find the row you came through still selected, or
/// the trail stops being a path and becomes a list of unrelated directories.
#[derive(Debug, Default, Clone)]
pub struct Column {
    /// Directory being listed, relative to the workspace root (`""` = root).
    pub dir: String,
    pub entries: Vec<FileEntry>,
    pub sel: usize,
}

impl Column {
    pub fn selected(&self) -> Option<&FileEntry> {
        self.entries.get(self.sel)
    }
}

/// The Files page's contents, fetched from `/v1/*` and drawn here.
///
/// A directory browser and, when one is open, an editor. The daemon used to own
/// a `FileTreePane` and an `EditorPane` with their own expansion, cursor,
/// scroll and text buffer, and render both into cells; none of that is state
/// the daemon can act on, so all of it lives here now.
///
/// ## Why a trail of columns rather than one listing
///
/// This was one directory and one cursor, and descending into a folder replaced
/// both. That made every folder a one-way trip you could only reverse by
/// remembering you had: nothing on screen said where you were or how you got
/// there, and `..` — added to say *that* up existed — still could not say what
/// was up there.
///
/// A trail answers both at once, the way the Finder's column view does. Every
/// directory on the path from the workspace root to where you are is a column,
/// still listed, with the row you came through still selected; `←` and `→` walk
/// it. Where you are is the shape of the whole thing, not a line of text you
/// have to read.
///
/// The columns to the right of the cursor are kept, not dropped, so `←` then `→`
/// lands back where it was without asking the daemon again. Moving the cursor
/// *is* what drops them — see [`Files::move_sel`].
#[derive(Debug)]
pub struct Files {
    /// The path from the workspace root to the deepest directory opened, one
    /// column each. **Never empty**: `cols[0]` is the root, and the whole page
    /// is written against that guarantee rather than against an `Option`.
    pub cols: Vec<Column>,
    /// Which column the cursor is in. Independent of the trail's length, since
    /// `←` walks back through columns without discarding them.
    pub col: usize,
    /// The open file, if there is one.
    pub open: Option<Editor>,
}

impl Default for Files {
    fn default() -> Self {
        Self { cols: vec![Column::default()], col: 0, open: None }
    }
}

/// One row of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// Git-changed, or containing something changed — the yellow marker.
    pub changed: bool,
}

/// Whether keys go to the buffer or to the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditMode {
    #[default]
    View,
    Edit,
}

/// One open file: its text, a cursor into it, and whether it has been changed.
///
/// **The buffer lives here now, and that is a deliberate trade.** The daemon's
/// `EditorPane` kept it server-side so unsaved edits survived a detach; a
/// client that owns its buffer loses that, and gains being an ordinary client —
/// the Mac and web clients never had server-side buffers either. What replaces
/// the guarantee is a refusal: closing a changed file needs the key twice, and
/// the second press is the one that discards.
#[derive(Debug)]
pub struct Editor {
    pub path: String,
    /// The text, with cursor, selection and undo. Editing is a solved widget
    /// problem and this is the same one the daemon used.
    pub area: TextArea<'static>,
    lang: Lang,
    /// The buffer as tokens, recomputed whenever the text changes. Held rather
    /// than computed per paint because a block comment's state depends on every
    /// line above it, so highlighting row 900 means highlighting rows 1..900.
    highlighted: Vec<Vec<(Token, String)>>,
    /// The same buffer as one byte per column, for the minimap to read.
    ///
    /// Held for the opposite reason to `highlighted`: that one is cached because
    /// it is expensive to *build*, this one because it is expensive to **walk**.
    /// Painting the text touches the rows on screen; painting a minimap touches
    /// the whole file by definition, and doing that over `String` runs once a
    /// frame is a scan of every character in the buffer at sixty hertz. See
    /// [`minimap::texture`].
    pub(crate) texture: Vec<Vec<u8>>,
    pub mode: EditMode,
    /// Changed since the last load or save.
    pub dirty: bool,
    /// A close was refused because the buffer was dirty; the next one discards.
    pub discard_armed: bool,
    /// View-mode scroll. Edit mode scrolls with the cursor, inside the widget.
    pub scroll: usize,
    /// The daemon stopped reading at its cap; there is more on disk.
    pub truncated: bool,
    pub notice: Option<String>,
}

impl Editor {
    pub fn new(path: String, text: &str, truncated: bool) -> Self {
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let lang = Lang::of(&path);
        let mut area = TextArea::new(lines.clone());
        // The widget's default underlines the line the cursor is on, which
        // reads as a selection in a terminal. The cursor itself is a reversed
        // cell, which is the only thing marking it — the real terminal cursor
        // is parked on the streamed pane.
        area.set_cursor_line_style(Style::default());
        area.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        let highlighted = Highlighter::lines(lang, &lines);
        Self {
            path,
            area,
            lang,
            texture: minimap::texture(&highlighted),
            highlighted,
            mode: EditMode::View,
            dirty: false,
            discard_armed: false,
            scroll: 0,
            truncated,
            notice: None,
        }
    }

    pub fn lines(&self) -> &[String] {
        self.area.lines()
    }

    /// Whether this buffer may be edited at all.
    ///
    /// A truncated read is a *prefix* of the file. Saving one would silently
    /// throw away everything past the daemon's cap, so the file opens read-only
    /// and says why.
    pub fn editable(&self) -> bool {
        !self.truncated
    }

    /// Enter edit mode, or explain why not.
    pub fn edit(&mut self) {
        if !self.editable() {
            self.notice = Some("read-only: only part of this file was read".into());
            return;
        }
        self.mode = EditMode::Edit;
        self.notice = None;
    }

    /// Leave edit mode, bringing the view to where the cursor was left.
    pub fn stop_editing(&mut self) {
        self.mode = EditMode::View;
        self.scroll = self.area.cursor().0;
        self.rehighlight();
    }

    /// Record that the buffer changed.
    pub fn touch(&mut self) {
        self.dirty = true;
        self.discard_armed = false;
        self.notice = None;
        self.rehighlight();
    }

    fn rehighlight(&mut self) {
        self.highlighted = Highlighter::lines(self.lang, self.area.lines());
        self.texture = minimap::texture(&self.highlighted);
    }

    /// The bytes to write, as the file should end up on disk.
    pub fn contents(&self) -> String {
        let mut text = self.area.lines().join("\n");
        text.push('\n');
        text
    }

    /// Whether it is safe to close. A dirty buffer refuses once and arms
    /// itself, so the keystroke that discards work is never the first one.
    pub fn may_close(&mut self) -> bool {
        if !self.dirty || self.discard_armed {
            return true;
        }
        self.discard_armed = true;
        self.notice = Some("unsaved changes — press again to discard, C-s to save".into());
        false
    }

    /// Record a successful write.
    pub fn saved(&mut self) {
        self.dirty = false;
        self.discard_armed = false;
        self.notice = Some("saved".into());
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let max = self.lines().len().saturating_sub(1) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max.max(0)) as usize;
    }
}

impl Files {
    /// The column the cursor is in. Never `None` — see [`Files::cols`].
    pub fn here(&self) -> &Column {
        let i = self.col.min(self.cols.len().saturating_sub(1));
        self.cols.get(i).expect("the trail always holds a root column")
    }

    fn here_mut(&mut self) -> &mut Column {
        let i = self.col.min(self.cols.len().saturating_sub(1));
        self.cols.get_mut(i).expect("the trail always holds a root column")
    }

    /// Directory the cursor is in, relative to the workspace root.
    pub fn dir(&self) -> &str {
        &self.here().dir
    }

    pub fn entries(&self) -> &[FileEntry] {
        &self.here().entries
    }

    pub fn sel(&self) -> usize {
        self.here().sel
    }

    pub fn selected(&self) -> Option<&FileEntry> {
        self.here().selected()
    }

    /// How many columns the trail holds.
    pub fn depth(&self) -> usize {
        self.cols.len()
    }

    /// Move the cursor within its column, dropping the trail to the right of it.
    ///
    /// The drop is the point, not a side effect: the columns to the right are
    /// what the old selection *contained*, so leaving them under a new one would
    /// draw a path that does not exist. `←`/`→` move between columns without
    /// coming through here, which is what lets them walk back and forth over a
    /// trail they did not have to re-fetch.
    pub fn move_sel(&mut self, delta: isize) {
        let here = self.here_mut();
        if here.entries.is_empty() {
            here.sel = 0;
        } else {
            let next = here.sel as isize + delta;
            here.sel = next.clamp(0, here.entries.len() as isize - 1) as usize;
        }
        if delta != 0 {
            self.cols.truncate(self.col + 1);
        }
    }

    /// Step the cursor one column left, towards the root.
    ///
    /// The trail is kept, so the column just left is still listed and `→` walks
    /// straight back into it.
    pub fn go_left(&mut self) -> bool {
        if self.col == 0 {
            return false;
        }
        self.col -= 1;
        true
    }

    /// Step the cursor one column right, if the selected directory is already
    /// the next column of the trail.
    ///
    /// `false` means the listing is not held and the caller has to fetch it.
    pub fn go_right(&mut self) -> bool {
        let Some(want) = self.selected().filter(|e| e.is_dir).map(|e| e.path.clone()) else {
            return false;
        };
        if self.cols.get(self.col + 1).is_some_and(|c| c.dir == want) {
            self.col += 1;
            return true;
        }
        false
    }

    /// The parent of the directory the cursor is in, or `None` at the root.
    pub fn parent(&self) -> Option<String> {
        parent_of(self.dir())
    }

    /// Put the cursor on `row` of trail column `col` — what a click does.
    ///
    /// `true` when that moved it, which is what tells a click it is the first of
    /// the pair rather than the one that opens. Out-of-range asks are ignored
    /// rather than clamped: they come from a pointer over a column that has
    /// since been dropped, and clamping would silently open the wrong row.
    pub fn point_at(&mut self, col: usize, row: usize) -> bool {
        let Some(column) = self.cols.get(col) else { return false };
        if row >= column.entries.len() {
            return false;
        }
        let moved = self.col != col || column.sel != row;
        self.col = col;
        self.cols[col].sel = row;
        if moved {
            self.cols.truncate(col + 1);
        }
        moved
    }

    /// Put a fresh listing of `dir` where it belongs in the trail.
    ///
    /// One rule covers descending, walking up and jumping somewhere unrelated:
    /// **the trail is the path from the root to `dir`**, so the columns that are
    /// still ancestors of it stay, and this listing goes immediately after them.
    /// Descending keeps everything to the left; walking up drops everything to
    /// the right; a jump keeps whatever prefix the two paths share.
    ///
    /// Re-listing the directory you are already in replaces that column and
    /// leaves the ones above it, because a directory is not its own ancestor —
    /// which is what makes this the right thing to call after a delete.
    pub fn land(&mut self, dir: String, entries: Vec<FileEntry>) {
        let keep = self.cols.iter().take_while(|c| is_ancestor(&c.dir, &dir)).count();
        // The cursor in the column that was already showing this directory is
        // worth keeping: a re-list after a delete should not throw the reader
        // back to the top of a long folder.
        let was = self.cols.get(keep).filter(|c| c.dir == dir).map(|c| c.sel).unwrap_or(0);
        self.cols.truncate(keep);
        self.cols.push(Column { dir, entries, sel: was });
        self.col = self.cols.len() - 1;
        self.clamp_all();
        self.mark_trail();
    }

    /// Keep every column's cursor inside its own listing.
    fn clamp_all(&mut self) {
        for c in &mut self.cols {
            c.sel = c.sel.min(c.entries.len().saturating_sub(1));
        }
        self.col = self.col.min(self.cols.len().saturating_sub(1));
    }

    /// Point each column's cursor at the row the next column came through.
    ///
    /// Without this a trail rebuilt by anything other than walking it — the
    /// listing that follows a delete, say — would draw the right directories
    /// with the wrong rows highlighted, which reads as a path that forks.
    fn mark_trail(&mut self) {
        for i in 0..self.cols.len().saturating_sub(1) {
            let want = self.cols[i + 1].dir.clone();
            if let Some(n) = self.cols[i].entries.iter().position(|e| e.path == want) {
                self.cols[i].sel = n;
            }
        }
    }
}

/// Whether `dir` is a strict ancestor of `of`, both workspace-relative.
///
/// The root (`""`) is an ancestor of everything but itself. Compared segment by
/// segment rather than by `starts_with`, or `src/co` would come out an ancestor
/// of `src/core` and the trail would keep a column that is not on the path.
fn is_ancestor(dir: &str, of: &str) -> bool {
    if dir == of {
        return false;
    }
    if dir.is_empty() {
        return true;
    }
    of.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// The directory above `dir`, or `None` when `dir` is the workspace root.
///
/// Shared by `Backspace` and by the `..` row the listing puts at the top, so the
/// key and the row cannot disagree about where up is. The root is `""` and has
/// no parent on purpose: walking up from it would leave the workspace, which is
/// the one place a project tree must not go.
pub fn parent_of(dir: &str) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    Some(dir.rsplit_once('/').map(|(head, _)| head.to_string()).unwrap_or_default())
}

/// What a diff is *of*, which is what decides where staging sends it.
///
/// The three cases are one operation with two booleans — `Index` or `Worktree`,
/// forwards or backwards — which is why they share a path here rather than
/// being written out three times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffKind {
    /// Worktree vs index. `Space` stages, `x` discards.
    Unstaged { path: Option<String> },
    /// Index vs HEAD. The same key unstages.
    Staged { path: Option<String> },
    /// A commit. History: nothing here can be staged.
    Commit { id: String, summary: String },
}

impl DiffKind {
    /// Whether this diff is something that can be staged at all. A commit's
    /// diff is history — there is no index side to move it to.
    pub fn mutable(&self) -> bool {
        !matches!(self, DiffKind::Commit { .. })
    }

    pub fn staged(&self) -> bool {
        matches!(self, DiffKind::Staged { .. })
    }

    /// The title the diff box wears, matching what the daemon's pane called
    /// itself so the screen does not change under the reader.
    pub fn title(&self) -> String {
        match self {
            DiffKind::Unstaged { path: Some(p) } => format!("diff {p}"),
            DiffKind::Unstaged { path: None } => "diff (unstaged)".into(),
            DiffKind::Staged { path: Some(p) } => format!("diff --staged {p}"),
            DiffKind::Staged { path: None } => "diff --staged".into(),
            DiffKind::Commit { id, summary } => {
                let short: String = id.chars().take(7).collect();
                format!("commit {short} {summary}")
            }
        }
    }
}

/// Whether `Space` takes a whole hunk or individual lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffMode {
    #[default]
    Read,
    Lines,
}

/// Where a display row sits in the patch: `(file, hunk, line-within-hunk)`.
type Anchor = (usize, usize, usize);

/// One drawn row of a diff.
///
/// A row rather than a string because this view draws four things on one line —
/// the two line numbers, the marker and the text — each in its own colour, and a
/// renderer handed `"+    let x = 1;"` cannot put the numbers back. One
/// `DiffRow` is exactly one row of the screen, which is what lets [`DiffView`]'s
/// `scroll`, `anchors` and `cursor_row` keep indexing the same list they always
/// did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffRow {
    /// A file's header: what it is called and how much of it moved.
    File {
        path: String,
        added: usize,
        removed: usize,
        /// `new file`, `deleted`, `renamed` — whatever the header said happened
        /// to the file itself, as opposed to its contents.
        note: Option<String>,
        folded: bool,
    },
    /// The rule under a file header. Its own row so that one `DiffRow` is one
    /// screen row everywhere; the alternative is a header that is sometimes two
    /// rows tall, which every scroll calculation would then have to know about.
    Rule,
    /// A `@@` separator, with the enclosing section git named.
    Hunk { old: usize, new: usize, section: String },
    /// A line of the file, numbered on whichever side it exists in.
    Line { old: Option<usize>, new: Option<usize>, origin: Origin, text: String },
    /// Something with no place in either file: `\ No newline at end of file`, or
    /// the placeholder an empty diff stands in for itself.
    Note(String),
}

/// Where the cursor is, as a position in the patch rather than a screen row —
/// so it survives a refresh that reflows the text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffCursor {
    pub file: usize,
    pub hunk: usize,
}

/// A unified diff, and a cursor into it.
///
/// A *view over* [`Patch`] rather than a list of strings: the rows on screen,
/// the hunk under the cursor and the subset that gets staged are all the same
/// parse, so the hunk you are looking at is the hunk that moves. That was true
/// of the daemon's `DiffPane` and it is the reason this is a port rather than a
/// rewrite — only the two ends changed. The patch text arrives from
/// `GET .../diff`, and the piece the cursor names goes back to
/// `POST .../git/apply`. Nothing in between is the daemon's business.
#[derive(Debug, Clone, Default)]
pub struct DiffView {
    pub kind: Option<DiffKind>,
    pub patch: Patch,
    /// Display rows, exactly as `patch` renders them.
    pub rows: Vec<DiffRow>,
    /// Maps a display row back to the patch. `None` for file headers, rules and
    /// hunk separators, which belong to no line.
    anchors: Vec<Option<Anchor>>,
    /// Files whose hunks are hidden, by index into `patch.files`. A many-file
    /// diff is unreadable without this — the working tree's is the case that
    /// made it necessary — and it is the one piece of view state that survives
    /// a re-read, because staging a hunk should not reopen every file you shut.
    folded: BTreeSet<usize>,
    /// Digits the widest line number in this patch needs, so the gutter is as
    /// narrow as this particular diff allows rather than as wide as any diff
    /// might be.
    digits: u16,
    pub scroll: usize,
    pub cursor: DiffCursor,
    /// Selected line indices within the cursor's hunk. Empty outside
    /// [`DiffMode::Lines`].
    picked: Vec<usize>,
    /// Which line-select cursor is on, as an index into the hunk's changed
    /// lines.
    line_cursor: usize,
    pub mode: DiffMode,
    pub notice: Option<String>,
    /// Rows the diff body has on screen, so paging and "scroll the cursor into
    /// view" match what is actually visible.
    ///
    /// Told to the view rather than measured during the paint: the paint takes
    /// `&self`, and threading a measurement back out of it would make the
    /// scroll depend on having painted once already.
    view_rows: u16,
}

impl DiffView {
    /// A diff of `kind`, from the patch text the daemon printed.
    pub fn new(kind: DiffKind, patch_text: &str) -> Self {
        let mut d = Self { kind: Some(kind), view_rows: 24, ..Self::default() };
        d.set_patch(patch_text);
        d
    }

    /// Re-read the patch, keeping the cursor where it can still stand.
    ///
    /// Called after every apply: staging a hunk removes it from the diff, so
    /// without the clamp the cursor walks off the end of the file it was just
    /// working on.
    pub fn set_patch(&mut self, text: &str) {
        self.patch = Patch::parse(text);
        // A file that is no longer in the diff must not keep a fold: the set is
        // indexed by position, so leaving a stale index in it folds whichever
        // file slid into that slot when the one above was staged away.
        self.folded.retain(|f| *f < self.patch.files.len());
        self.digits = line_number_digits(&self.patch);
        self.relayout();
        self.clamp_cursor();
    }

    /// Rebuild the display rows from the patch and the folds. Split out because
    /// folding changes the rows without changing the patch, and re-parsing to
    /// close a file would throw away the cursor for no reason.
    fn relayout(&mut self) {
        let (rows, anchors) = render_rows(&self.patch, &self.folded);
        if rows.is_empty() {
            self.patch = Patch::default();
            self.anchors = vec![None];
            self.rows = vec![DiffRow::Note("(no differences)".to_string())];
        } else {
            self.rows = rows;
            self.anchors = anchors;
        }
    }

    /// Open or shut the file the cursor is in.
    ///
    /// Nothing else about the cursor moves: the hunk it names is still the hunk
    /// `Space` stages, so folding a file you are working in and unfolding it
    /// again puts you back exactly where you were.
    pub fn toggle_fold(&mut self) {
        if self.patch.files.is_empty() {
            return;
        }
        let f = self.cursor.file;
        if !self.folded.insert(f) {
            self.folded.remove(&f);
        }
        self.relayout();
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(1));
        self.scroll_to_cursor();
    }

    /// Shut every file, or open every file — whichever leaves more of the diff
    /// visible than it is now. On a twenty-file working tree this is the only
    /// affordable way to get an overview.
    pub fn toggle_fold_all(&mut self) {
        let all = 0..self.patch.files.len();
        if self.folded.len() == self.patch.files.len() {
            self.folded.clear();
        } else {
            self.folded = all.collect();
        }
        self.relayout();
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(1));
        self.scroll_to_cursor();
    }

    /// Cells of chrome before a line's text: the cursor marker, and the two
    /// line-number columns when the body is wide enough to spare them.
    ///
    /// Public because a drag-selection has to start after it — line numbers are
    /// chrome drawn inside the text, and a copy that took them pastes code that
    /// does not compile. `crate::selection` asks this rather than reading a
    /// constant, because the answer depends on this patch and this box.
    pub fn gutter_w(&self, inner_w: u16) -> u16 {
        DIFF_GUTTER_W + self.numbers_w(inner_w)
    }

    /// Width of the `old new │` block, or zero when the body cannot spare it.
    ///
    /// The numbers are the first thing given up on a narrow body, for the reason
    /// the commit graph gives up its lanes: they are an orientation aid over the
    /// text, and a column of them that leaves the text twenty cells wide has
    /// taken more than it gave.
    fn numbers_w(&self, inner_w: u16) -> u16 {
        let w = 2 * self.digits + 3;
        if inner_w >= DIFF_GUTTER_W + w + DIFF_TEXT_MIN_W {
            w
        } else {
            0
        }
    }

    fn clamp_cursor(&mut self) {
        if self.patch.files.is_empty() {
            self.cursor = DiffCursor::default();
            self.picked.clear();
            self.mode = DiffMode::Read;
            return;
        }
        self.cursor.file = self.cursor.file.min(self.patch.files.len() - 1);
        let hunks = self.patch.files[self.cursor.file].hunks.len();
        if hunks == 0 {
            self.cursor.hunk = 0;
        } else if self.cursor.hunk >= hunks {
            self.cursor.hunk = hunks - 1;
        }
        let changed = self.changed_indices().len();
        if changed == 0 {
            self.mode = DiffMode::Read;
        }
        self.line_cursor = self.line_cursor.min(changed.saturating_sub(1));
        let hunk_lines = self.current_hunk().map_or(0, |h| h.lines.len());
        self.picked.retain(|i| *i < hunk_lines);
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(1));
    }

    fn current_hunk(&self) -> Option<&Hunk> {
        self.patch.files.get(self.cursor.file)?.hunks.get(self.cursor.hunk)
    }

    /// The selectable (added/removed) line indices of the hunk under the cursor.
    fn changed_indices(&self) -> Vec<usize> {
        self.current_hunk().map(|h| h.changed_line_indices()).unwrap_or_default()
    }

    fn mutable(&self) -> bool {
        self.kind.as_ref().is_some_and(DiffKind::mutable)
    }

    /// Move the cursor `delta` hunks, across file boundaries, and bring it into
    /// view.
    pub fn step_hunk(&mut self, delta: isize) {
        let flat: Vec<DiffCursor> = self
            .patch
            .files
            .iter()
            .enumerate()
            .flat_map(|(f, file)| {
                (0..file.hunks.len()).map(move |h| DiffCursor { file: f, hunk: h })
            })
            .collect();
        if flat.is_empty() {
            return;
        }
        let at = flat.iter().position(|c| *c == self.cursor).unwrap_or(0);
        let next = (at as isize + delta).clamp(0, flat.len() as isize - 1) as usize;
        self.cursor = flat[next];
        self.mode = DiffMode::Read;
        self.picked.clear();
        self.line_cursor = 0;
        // Stepping into a file you had shut opens it. The alternative is a
        // cursor sitting on a hunk that is not on screen, with `Space` about to
        // stage something you cannot see.
        if self.folded.remove(&self.cursor.file) {
            self.relayout();
        }
        self.scroll_to_cursor();
    }

    /// Drop into line-select, so `Space` takes individual lines.
    pub fn line_select(&mut self) {
        if self.changed_indices().is_empty() {
            self.notice = Some("nothing to pick in this hunk".into());
            return;
        }
        self.mode = DiffMode::Lines;
        self.line_cursor = 0;
        self.picked.clear();
        self.scroll_to_cursor();
    }

    pub fn cancel_line_select(&mut self) {
        self.mode = DiffMode::Read;
        self.picked.clear();
    }

    /// Move the line-select cursor within the hunk.
    pub fn step_line(&mut self, delta: isize) {
        let n = self.changed_indices().len();
        if n == 0 {
            return;
        }
        let next = self.line_cursor as isize + delta;
        self.line_cursor = next.clamp(0, n as isize - 1) as usize;
        self.scroll_to_cursor();
    }

    /// Take or drop the line under the line-select cursor, then advance — so a
    /// run of lines is Space-Space-Space rather than Space-j-Space-j.
    pub fn pick_line(&mut self) {
        if let Some(&i) = self.changed_indices().get(self.line_cursor) {
            match self.picked.iter().position(|p| *p == i) {
                Some(at) => {
                    self.picked.remove(at);
                }
                None => self.picked.push(i),
            }
        }
        self.step_line(1);
    }

    /// Scroll the body, in rows.
    pub fn scroll_by(&mut self, delta: isize) {
        let max = self.rows.len().saturating_sub(1) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max.max(0)) as usize;
    }

    /// Tell the view how tall its body is. [`diff_body_rows`] computes it from
    /// the same geometry the paint uses.
    pub fn set_view_rows(&mut self, rows: u16) {
        self.view_rows = rows;
    }

    /// One screenful, one row short so a page keeps a line of context.
    pub fn page(&self) -> usize {
        self.view_rows.saturating_sub(1).max(1) as usize
    }

    pub fn scroll_to_end(&mut self) {
        self.scroll = self.rows.len().saturating_sub(1);
    }

    /// The display row the cursor is on: the hunk header in read mode, the
    /// selected line in line-select.
    fn cursor_row(&self) -> Option<usize> {
        let want_line = match self.mode {
            DiffMode::Lines => self.changed_indices().get(self.line_cursor).copied(),
            DiffMode::Read => None,
        };
        let row = match want_line {
            Some(li) => self
                .anchors
                .iter()
                .position(|a| *a == Some((self.cursor.file, self.cursor.hunk, li))),
            // The hunk header is the row just before the hunk's first line.
            None => self
                .anchors
                .iter()
                .position(|a| matches!(a, Some((f, h, _)) if *f == self.cursor.file && *h == self.cursor.hunk))
                .map(|i| i.saturating_sub(1)),
        };
        // A folded file has no anchored rows at all, so the cursor shows on the
        // one row it still has: its header. Without this the highlight vanishes
        // the moment you shut a file, and `scroll_to_cursor` stops working —
        // which reads as the page having lost the cursor entirely.
        row.or_else(|| {
            self.rows
                .iter()
                .enumerate()
                .filter(|(_, r)| matches!(r, DiffRow::File { .. }))
                .nth(self.cursor.file)
                .map(|(i, _)| i)
        })
    }

    fn scroll_to_cursor(&mut self) {
        let Some(row) = self.cursor_row() else { return };
        let h = self.page();
        if row < self.scroll {
            self.scroll = row;
        } else if row >= self.scroll + h {
            self.scroll = row + 1 - h;
        }
    }

    /// The patch to send to `git/apply`, and how to apply it: the whole hunk in
    /// read mode, the picked lines in line-select.
    ///
    /// `discard` reverse-applies to the worktree; otherwise it goes to the
    /// index, forwards for an unstaged diff and backwards for a staged one.
    ///
    /// `None` (with a notice set) when there is nothing to send — which is a
    /// refusal, not a failure, so the caller does not need to distinguish them.
    pub fn selection(&mut self, discard: bool) -> Option<(String, ApplyTarget, bool)> {
        self.notice = None;
        let kind = self.kind.clone()?;
        if !kind.mutable() {
            return None;
        }
        // Discard throws away a worktree change, and a staged diff is not
        // showing one — the daemon's rail does not offer the key here, so
        // neither does this. Reverse-applying it to the worktree would undo an
        // edit the reader is looking at from the other side.
        if discard && kind.staged() {
            return None;
        }
        let lines = match self.mode {
            DiffMode::Read => None,
            DiffMode::Lines if self.picked.is_empty() => {
                self.notice = Some("no lines picked".into());
                return None;
            }
            DiffMode::Lines => {
                let mut p = self.picked.clone();
                p.sort_unstable();
                Some(p)
            }
        };
        let sel = Selection { file: self.cursor.file, hunk: self.cursor.hunk, lines };
        let Some(patch) = self.patch.subset(&sel) else {
            self.notice = Some("nothing to apply".into());
            return None;
        };
        Some(if discard {
            (patch, ApplyTarget::Worktree, true)
        } else {
            (patch, ApplyTarget::Index, kind.staged())
        })
    }

    /// The key hints the footer row shows, which change with the mode. The
    /// daemon drew these from its `verbs` table; the labels are the same words
    /// so the muscle memory survives.
    fn hints(&self) -> String {
        // `z` earns a slot only where there is a second file to shut; on a
        // one-file diff it works and says nothing, which is the right trade for
        // a row this crowded.
        let fold = if self.patch.files.len() > 1 { "   z fold" } else { "" };
        if !self.mutable() {
            return format!("] next hunk   [ prev hunk{fold}   r refresh   esc close");
        }
        match self.mode {
            DiffMode::Read => {
                let stage = if self.kind.as_ref().is_some_and(DiffKind::staged) {
                    "space unstage hunk"
                } else {
                    "space stage hunk"
                };
                let discard = if self.kind.as_ref().is_some_and(DiffKind::staged) {
                    ""
                } else {
                    "   x discard hunk"
                };
                format!(
                    "] next hunk   [ prev hunk   {stage}   v pick lines{discard}{fold}   esc close"
                )
            }
            DiffMode::Lines => {
                "j/k line   space pick   enter apply picked   v cancel   esc close".into()
            }
        }
    }
}

/// Lay the patch out as display rows, with each row's place in the model beside
/// it.
///
/// Built from the parsed patch rather than from the diff text, so every row on
/// screen can be pointed back at a `(file, hunk, line)` — which is what lets
/// `Space` mean "this line" instead of "row 27 of some string list".
fn render_rows(patch: &Patch, folded: &BTreeSet<usize>) -> (Vec<DiffRow>, Vec<Option<Anchor>>) {
    let mut rows = Vec::new();
    let mut anchors = Vec::new();
    for (f, file) in patch.files.iter().enumerate() {
        // The four lines git puts above every file — `diff --git`, `index`,
        // `---`, `+++` — are three restatements of the path and a pair of
        // blob hashes. They used to be drawn verbatim, which cost four rows per
        // file to say what one row says better; what is *not* in the path lives
        // on as `note`, so a rename or a new file still announces itself.
        let fold = folded.contains(&f);
        rows.push(DiffRow::File {
            path: file_label(file),
            added: count(file, Origin::Added),
            removed: count(file, Origin::Removed),
            note: file_note(file),
            folded: fold,
        });
        anchors.push(None);
        rows.push(DiffRow::Rule);
        anchors.push(None);
        if fold {
            continue;
        }
        for (h, hunk) in file.hunks.iter().enumerate() {
            rows.push(DiffRow::Hunk {
                old: hunk.old_start,
                new: hunk.new_start,
                section: hunk.section.clone(),
            });
            anchors.push(None);
            // The two sides count independently, which is the whole point of
            // showing both: a `-` line has no number on the new side because it
            // is not in the new file, and an added one has none on the old.
            let (mut old, mut new) = (hunk.old_start, hunk.new_start);
            for (l, line) in hunk.lines.iter().enumerate() {
                let (o, n) = match line.origin {
                    Origin::Context => {
                        let at = (Some(old), Some(new));
                        old += 1;
                        new += 1;
                        at
                    }
                    Origin::Removed => {
                        let at = (Some(old), None);
                        old += 1;
                        at
                    }
                    Origin::Added => {
                        let at = (None, Some(new));
                        new += 1;
                        at
                    }
                    // Not a line of either file — an annotation on the one above
                    // — so it advances neither counter and wears neither number.
                    Origin::NoNewline => (None, None),
                };
                rows.push(DiffRow::Line {
                    old: o,
                    new: n,
                    origin: line.origin,
                    text: line.text.clone(),
                });
                // Anchored even though it cannot be picked: `picked` holds
                // indices into `hunk.lines`, and a row model that skipped one
                // would shift every index after it.
                anchors.push(Some((f, h, l)));
            }
        }
    }
    (rows, anchors)
}

/// How many lines of one origin a file's hunks hold — the `+12 -3` on its
/// header, which is the number a reader actually wants and the one git's own
/// header does not carry.
fn count(file: &FilePatch, origin: Origin) -> usize {
    file.hunks.iter().flat_map(|h| h.lines.iter()).filter(|l| l.origin == origin).count()
}

/// What to call a file: its new name, its old one when it was deleted, and both
/// when it moved.
fn file_label(file: &FilePatch) -> String {
    const NULL: &str = "/dev/null";
    match (file.old_path.as_str(), file.new_path.as_str()) {
        (NULL | "", new) => new.to_string(),
        (old, NULL | "") => old.to_string(),
        (old, new) if old != new => format!("{old} -> {new}"),
        (_, new) => new.to_string(),
    }
}

/// What happened to the file itself, as opposed to its contents. Read off the
/// header git wrote rather than inferred from the paths, because a mode change
/// says so there and nowhere else.
fn file_note(file: &FilePatch) -> Option<String> {
    for line in &file.header {
        if line.starts_with("new file mode") {
            return Some("new file".into());
        }
        if line.starts_with("deleted file mode") {
            return Some("deleted".into());
        }
        if line.starts_with("rename from") {
            return Some("renamed".into());
        }
        if line.starts_with("old mode") {
            return Some("mode changed".into());
        }
    }
    None
}

/// Digits the widest line number in a patch needs.
///
/// Measured from the last line each hunk reaches rather than from its start, so
/// a hunk that begins at 998 and runs twenty lines gets the four columns it
/// ends up needing. Floored at three so a short diff does not draw a gutter
/// that jitters as hunks are staged away, and capped so a generated file with a
/// million lines cannot eat the body.
fn line_number_digits(patch: &Patch) -> u16 {
    let mut max = 0usize;
    for file in &patch.files {
        for hunk in &file.hunks {
            let old =
                hunk.old_start + hunk.lines.iter().filter(|l| l.origin != Origin::Added).count();
            let new =
                hunk.new_start + hunk.lines.iter().filter(|l| l.origin != Origin::Removed).count();
            max = max.max(old).max(new);
        }
    }
    (max.to_string().len() as u16).clamp(3, 6)
}

/// A modal drawn over the workbench.
///
/// One at a time by construction: an overlay is a question the interface is
/// asking, and two questions at once has no sensible answer. Client-owned like
/// the rest of [`View`] — the daemon used to hold one of these per connected
/// client, which is most of what made its per-client state a whole TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// A chooser: agents to spawn, workspaces to open, branches to check out.
    /// One shape for all of them, because they differ only in what fills the
    /// list and what happens on Enter.
    List(ListOverlay),
    /// A line of text being typed — a commit message, a branch name.
    Prompt(PromptOverlay),
    /// A yes/no about something that is about to happen.
    Confirm(ConfirmOverlay),
    /// Typing and choosing at once: a query at the top, its hits below.
    Search(SearchOverlay),
    /// A window from outside the workbench: it says something, may ask for a
    /// line of text, shows why an answer failed, and offers buttons. See
    /// [`dialog`].
    Dialog(DialogOverlay),
    /// Go to a worktree of a project, or make one. See [`worktrees`].
    Worktrees(worktrees::WorktreeOverlay),
}

/// Find a file, or a line in one.
///
/// A prompt and a list in one box, because the two are one action: every
/// keystroke narrows the list, and separating them would mean typing a query,
/// pressing Enter, and only then finding out it matched nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchOverlay {
    pub query: String,
    pub cursor: usize,
    /// What the last answered query found. Rows are `path` or `path:line`.
    pub hits: Vec<SearchHit>,
    pub sel: usize,
    /// A query has gone out and its answer has not come back. Shown, because a
    /// grep over a large tree is not instant and a list that has not caught up
    /// yet otherwise looks like a list with no matches.
    pub searching: bool,
}

/// One row of the search results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: String,
    pub line: Option<u32>,
    pub preview: String,
}

impl SearchOverlay {
    pub fn move_sel(&mut self, delta: isize) {
        if self.hits.is_empty() {
            self.sel = 0;
            return;
        }
        let next = self.sel as isize + delta;
        self.sel = next.clamp(0, self.hits.len() as isize - 1) as usize;
    }

    pub fn chosen(&self) -> Option<&SearchHit> {
        self.hits.get(self.sel)
    }

    /// How a hit reads: a path, and where in it when that is known.
    pub fn label(hit: &SearchHit) -> String {
        match (hit.line, hit.preview.is_empty()) {
            (Some(n), false) => format!("{}:{n}  {}", hit.path, hit.preview),
            (Some(n), true) => format!("{}:{n}", hit.path),
            (None, _) => hit.path.clone(),
        }
    }

    pub fn insert(&mut self, c: char) {
        let at = self.byte_at(self.cursor);
        self.query.insert(at, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let from = self.byte_at(self.cursor - 1);
        let to = self.byte_at(self.cursor);
        self.query.replace_range(from..to, "");
        self.cursor -= 1;
    }

    fn byte_at(&self, i: usize) -> usize {
        self.query.char_indices().nth(i).map(|(b, _)| b).unwrap_or(self.query.len())
    }
}

/// A single-line text editor in a box.
///
/// One line, not a buffer: every prompt the workbench asks is a name or a
/// message, and a full editor here would be the third text-editing
/// implementation in the client after the pane and [`Editor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOverlay {
    pub title: String,
    pub text: String,
    /// Caret position, as a char index in `0..=text.chars().count()`. Chars
    /// rather than bytes because a commit message is prose and prose has
    /// multi-byte characters in it.
    pub cursor: usize,
    pub kind: PromptKind,
    /// Shown under the input — what is about to be committed, usually.
    pub subtitle: Option<String>,
}

/// What pressing Enter in a prompt does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    /// A label of one's own for the chat the tag menu was opened on.
    NewLabel(TagMenu),
    Commit {
        all: bool,
    },
    /// Create a branch here and switch to it.
    NewBranch,
    /// Tag the commit you are on.
    NewTag,
    /// A branch name for a new worktree; its directory is derived from it.
    NewWorktree,
    /// The `:` prompt. Its text is a line of the same mini-language `[keys]`
    /// binds, so typing a command and binding one are the same vocabulary.
    Command,
    /// An ssh destination to connect, typed rather than picked — the machines
    /// that are not `Host` entries in `~/.ssh/config`.
    SshDestination,
    /// A name for a folder to create in the picker, and the folder to create it
    /// in.
    ///
    /// It carries `dir` because there is one overlay: asking for the name
    /// *replaces* the browse list, so by the time the name has been typed, the
    /// list that knew where "here" was is gone. Reading the picker's directory
    /// off the view instead would be a second place that has to be kept true.
    NewFolder {
        dir: String,
    },
    /// A new template prompt, typed as `name: text`. Saved to `[[prompts]]`.
    SavePrompt,
}

impl PromptOverlay {
    pub fn insert(&mut self, c: char) {
        let at = self.byte_at(self.cursor);
        self.text.insert(at, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let from = self.byte_at(self.cursor - 1);
        let to = self.byte_at(self.cursor);
        self.text.replace_range(from..to, "");
        self.cursor -= 1;
    }

    pub fn delete(&mut self) {
        let len = self.text.chars().count();
        if self.cursor >= len {
            return;
        }
        let from = self.byte_at(self.cursor);
        let to = self.byte_at(self.cursor + 1);
        self.text.replace_range(from..to, "");
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let len = self.text.chars().count() as isize;
        self.cursor = (self.cursor as isize + delta).clamp(0, len) as usize;
    }

    pub fn to_start(&mut self) {
        self.cursor = 0;
    }

    pub fn to_end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    /// The byte offset of char index `i`. The caret is counted in chars and the
    /// string is indexed in bytes, and mixing the two panics on the first
    /// accented character someone types.
    fn byte_at(&self, i: usize) -> usize {
        self.text.char_indices().nth(i).map(|(b, _)| b).unwrap_or(self.text.len())
    }
}

/// A yes/no, with the thing it is about spelled out above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmOverlay {
    pub title: String,
    /// What is about to happen, e.g. `M src/main.rs  +12 -3`.
    pub header: String,
    /// `true` while the destructive answer is selected. Starts `false`, so the
    /// keystroke that throws work away is never the one that opened the box.
    pub yes: bool,
    pub kind: ConfirmKind,
}

/// What confirming does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmKind {
    /// Throw away a file's worktree changes.
    Discard { path: String },
    /// Delete a file off disk, from the Files page. A different question from
    /// [`ConfirmKind::Discard`], which only ever takes a file back to what git
    /// already has: this one leaves nothing to restore from.
    DeleteFile { path: String },
    /// Close a workspace, killing everything running in it.
    /// Close a workspace, and everything running in it.
    ///
    /// Carries the machine as well as the id. BOOTH's fleet spans daemons, so
    /// the row you pressed `[x]` on is routinely not on the tab you are looking
    /// at — and a `SessionId` is only unique on its own daemon, so sending the
    /// DELETE to the active one would close whatever happens to hold that id
    /// here. The same reason [`MenuTarget::Agent`] carries all three.
    CloseWorkspace { daemon: usize, id: SessionId, name: String },
    /// A git-menu row the table marked destructive. Which one is held on
    /// [`View::pending_menu_action`] rather than in here, so this enum does
    /// not have to know the menu's vocabulary.
    MenuAction,
    /// A chosen row that destroys something, now that there is a name to put
    /// in the question.
    Pick { target: PickTarget, value: String, label: String },
    /// A newer release is out, and this machine can install it.
    ///
    /// The odd one out in here: every other kind is asking before something is
    /// thrown away, so `no` means "leave it alone" and nothing more. This one
    /// means "not this version, ever" and is written to `[update]
    /// declined_version` — which is why [`crate::workbench`] routes a confirm
    /// box's `no` through the same answering path as its `yes` rather than just
    /// dropping the overlay. `esc` still dismisses without answering, and that
    /// is the way to be asked again next launch.
    Update { version: String },
    /// The daemon this tab is attached to should update *itself*.
    ///
    /// A different question from [`ConfirmKind::Update`], not a parameter of
    /// it, because it is about a different machine: the version is unknown
    /// here (the far daemon does its own check), and `no` means "not now" with
    /// nothing to record — `declined_version` is this client's file, about this
    /// client's binary.
    UpdateDaemon { host: String },
    /// The daemon on *this* machine is a different build from the client
    /// talking to it, and should be stopped so it comes back on this one.
    ///
    /// Not [`ConfirmKind::UpdateDaemon`] with the host left out, because
    /// nothing is fetched: the build being asked for is the one already
    /// running here, and a local daemon is spawned from this binary. And not
    /// [`ConfirmKind::Update`] either — that replaces the file on disk, this
    /// only restarts what is running.
    RestartDaemon,
}

/// A titled list with a cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListOverlay {
    pub title: String,
    pub items: Vec<String>,
    /// What each row *means*, when that differs from what it says: a stash's
    /// index, a worktree's path, a branch name without the `*` that marks the
    /// checked-out one. Same length as `items` when present.
    ///
    /// One field rather than a per-kind rule for turning a label back into a
    /// value — parsing `stash@{3}` out of a display string to get `3` works
    /// right up until a stash message contains one.
    pub values: Option<Vec<String>>,
    pub sel: usize,
    /// A bar to draw after each row, 0 to [`METER_CELLS`] cells long, same
    /// length as `items` when present. Only the agent picker uses it, and it
    /// draws only when the terminal has room — see [`meters_fit`].
    pub meters: Option<Vec<u8>>,
    /// What the caller does with the chosen row.
    pub kind: ListKind,
    /// The cell the right button went down on, for a context menu it opened;
    /// the box is drawn beside it rather than centred. `None` everywhere else,
    /// including the same menu reached with `m`, which has no pointer to follow.
    /// Read only for [`ListKind::Menu`] and [`ListKind::Tags`].
    pub anchor: Option<(u16, u16)>,
}

impl Overlay {
    /// This overlay, drawn at the pointer if it is a list. See
    /// [`ListOverlay::anchor`].
    pub fn at(mut self, x: u16, y: u16) -> Self {
        if let Overlay::List(list) = &mut self {
            list.anchor = Some((x, y));
        }
        self
    }
}

/// Labels offered before anyone has made one; the others in use in the fleet
/// are added as they appear. The browser's menu offers the same four.
pub const LABEL_SUGGESTIONS: [&str; 4] = ["review", "blocked", "bug", "idea"];

/// A chat's role and labels as the tag menu holds them, with where to send a
/// change. Carried by the menu rather than read from the fleet when it is
/// answered, so a pick shows its tick before the daemon's event comes back and
/// the cursor having moved does not retarget it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagMenu {
    pub daemon: usize,
    pub workspace: SessionId,
    pub pane: PaneId,
    pub title: String,
    pub role: Option<String>,
    pub labels: Vec<String>,
    /// Labels to offer: the suggestions plus any in use elsewhere in the fleet.
    pub known: Vec<String>,
}

/// What a row of the tag menu does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagRow {
    Role(&'static str),
    Label(String),
    NewLabel,
    Clear,
    /// A row of the chat's close menu, by its index in [`MenuTarget::rows`].
    /// Here so the AGENTS rail's right button, which has no `[x]` beside it,
    /// still reaches "close others" and "close all agents".
    Close(usize),
}

impl TagMenu {
    /// Every row, in order. One table for the drawing and the dispatch, as
    /// [`MenuTarget::rows`] is.
    pub fn rows(&self) -> Vec<TagRow> {
        let mut rows: Vec<TagRow> =
            butai_protocol::api::AGENT_ROLES.iter().map(|r| TagRow::Role(r)).collect();
        // A label the chat carries that is not offered must still be shown, or
        // it could be added and never taken off.
        let extra = self.labels.iter().filter(|l| !self.known.contains(l));
        rows.extend(self.known.iter().chain(extra).cloned().map(TagRow::Label));
        rows.push(TagRow::NewLabel);
        rows.push(TagRow::Clear);
        rows.extend((0..self.target().rows().len()).map(TagRow::Close));
        rows
    }

    /// The chat as the close menu names it, for the [`TagRow::Close`] rows.
    pub fn target(&self) -> MenuTarget {
        MenuTarget::Agent { daemon: self.daemon, workspace: self.workspace, pane: self.pane }
    }

    /// The menu as a list overlay, with the cursor kept on `sel`.
    pub fn overlay(&self, sel: usize) -> ListOverlay {
        let close = self.target().rows();
        let items = self
            .rows()
            .iter()
            .map(|r| match r {
                TagRow::Role(name) => {
                    let on = self.role.as_deref() == Some(*name);
                    format!("{} role  {name}", if on { "●" } else { "○" })
                }
                TagRow::Label(l) => {
                    format!("{} label #{l}", if self.labels.contains(l) { "✓" } else { " " })
                }
                TagRow::NewLabel => "  new label…".to_string(),
                TagRow::Clear => "  clear tags".to_string(),
                TagRow::Close(i) => {
                    format!("  {}", close.get(*i).map_or("", |r| r.0).to_lowercase())
                }
            })
            .collect::<Vec<_>>();
        ListOverlay {
            title: format!("TAG {}", self.title),
            sel: sel.min(items.len().saturating_sub(1)),
            items,
            values: None,
            meters: None,
            kind: ListKind::Tags(self.clone()),
            anchor: None,
        }
    }

    /// The menu after row `row` is chosen, or `None` for a row that is not a
    /// change (`new label…`, a close row) or one that would break a limit.
    pub fn pick(&self, row: usize) -> Option<TagMenu> {
        let mut next = self.clone();
        match self.rows().get(row)? {
            TagRow::Role(r) => {
                next.role = (self.role.as_deref() != Some(*r)).then(|| (*r).to_string());
            }
            TagRow::Label(l) => {
                if let Some(at) = next.labels.iter().position(|x| x == l) {
                    next.labels.remove(at);
                } else if next.labels.len() < butai_protocol::api::MAX_LABELS {
                    next.labels.push(l.clone());
                } else {
                    return None;
                }
            }
            TagRow::Clear => {
                next.role = None;
                next.labels.clear();
            }
            TagRow::NewLabel | TagRow::Close(_) => return None,
        }
        Some(next)
    }
}

/// Why a list is open, so the loop knows what Enter means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListKind {
    /// Which space to look at. Rows are [`Page::ORDER`] with their badges, and
    /// the choice is read by index rather than by label — the label carries a
    /// cursor mark and a badge, and parsing a page name back out of `"> agents
    /// 2!"` is the kind of thing that works until a badge changes shape.
    Space,
    SpawnAgent,
    /// Spawn into a *named* workspace on a named daemon, rather than into the
    /// tab the view happens to be on.
    ///
    /// BOOTH's fleet is a list of every project on every machine, so "the
    /// active workspace" is the wrong workspace there by construction. It also
    /// carries no `d`: pinning is a client-wide default, and pinning one
    /// globally from *a project's* picker is a different act with the same
    /// keystroke. A project that wants its own agent says so in its own
    /// `.butai.toml`, which is where [`SpaceRow::preferred`] reads it from.
    SpawnAgentIn {
        daemon: usize,
        workspace: SessionId,
    },
    /// List an agent under another open worktree of its project. The values are
    /// workspace ids.
    MoveAgent {
        daemon: usize,
        workspace: SessionId,
        pane: PaneId,
    },
    /// Close a worktree, or close and delete it. `base` is another checkout of
    /// the same repository, which is where git has to stand to remove this one.
    CloseWorktree {
        daemon: usize,
        workspace: SessionId,
        base: SessionId,
        path: String,
        branch: Option<String>,
    },
    /// Check out the chosen branch. The current one is marked in the row and
    /// choosing it is a no-op the daemon shrugs off.
    Branch,
    /// A right-click context menu. Everything on it is reachable another way —
    /// `x` on a rail row, `X` on a workspace — so this is a shortcut, not a
    /// capability, and it carries what it was opened on rather than reading the
    /// cursor: by the time it is answered the cursor may have moved.
    Menu(MenuTarget),
    /// The right-click menu on a BOOTH chat: its role and labels. Rows are read
    /// by index, as [`TagMenu::rows`] lays them out.
    Tags(TagMenu),
    /// Bring another machine into the tab bar. Rows are `~/.ssh/config`
    /// aliases, read here rather than fetched: the file is the *client's*, and
    /// which machines this person uses is not something the daemon they happen
    /// to be attached to has any business knowing.
    Host,
    /// Which connected machine to open a workspace on.
    ///
    /// Distinct from [`Host`](Self::Host): that one brings a *new* machine into
    /// the bar and its rows come from `~/.ssh/config`; this one chooses among
    /// the machines already here, and its rows are daemon indices.
    Machine,
    /// Choose the thing an already-decided operation acts on.
    Pick(PickTarget),
    /// The git menu's top level: choose a group.
    GitGroups,
    /// How BOOTH's fleet is ordered. Rows are [`FleetOrder::ALL`], read by
    /// index.
    FleetOrder,
    /// One group of the git menu. `..` goes back up.
    GitGroup(crate::git_menu::MenuGroup),
    /// Looking through the filesystem for somewhere to open a workspace.
    ///
    /// Carries the directory being listed, because a row means either "descend
    /// from here" or "open here" and neither can be read without knowing where
    /// "here" is. And the folder above it, as the machine it is on names it:
    /// `C:\Users` has no parent to a client that splits paths on `/`.
    Browse {
        dir: String,
        parent: Option<String>,
    },
    Theme,
    /// A URL on screen. Enter opens it on the machine this client is running
    /// on, `y` copies it — see [`crate::links`].
    Links,
    /// The template prompts from `[[prompts]]`, then a row that saves a new
    /// one. Enter pastes the highlighted prompt into the staged pane, `y`
    /// copies it, `d` deletes it. Rows carry their index in `values`, or
    /// [`PROMPT_NEW`] for the last row.
    Prompts,
}

/// The value of the template picker's last row, the one that saves a prompt.
pub const PROMPT_NEW: &str = "+new";

/// What the template picker's last row says.
pub const PROMPT_NEW_LABEL: &str = "+ save a new prompt…";

/// How much of a prompt's text its row previews.
const PROMPT_PREVIEW: usize = 56;

/// The template picker, with the cursor on row `sel`.
///
/// One row per template, its name padded to the widest one and its text's
/// first line beside it, so a row says both what it is called and what it
/// sends. The save row is always last, so an empty list is still a way in.
pub fn prompts_overlay(prompts: &[crate::config::PromptTemplate], sel: usize) -> Overlay {
    let name_w = prompts.iter().map(|p| p.name.chars().count()).max().unwrap_or(0).min(24);
    let mut items: Vec<String> = prompts
        .iter()
        .map(|p| {
            let name = ellipsize(&p.name, name_w);
            let first = p.text.lines().next().unwrap_or_default();
            let more = p.text.lines().nth(1).is_some();
            let mut preview = ellipsize(first, PROMPT_PREVIEW);
            if more && preview.chars().count() < PROMPT_PREVIEW {
                preview.push_str(" …");
            }
            format!("{name:<name_w$}   {preview}")
        })
        .collect();
    items.push(PROMPT_NEW_LABEL.into());
    let mut values: Vec<String> = (0..prompts.len()).map(|i| i.to_string()).collect();
    values.push(PROMPT_NEW.into());
    Overlay::List(ListOverlay {
        title: "PROMPTS — enter sends · y copies · d deletes".into(),
        sel: sel.min(items.len() - 1),
        items,
        values: Some(values),
        kind: ListKind::Prompts,
        meters: None,
        anchor: None,
    })
}

/// The box that asks for a new template, as `name: text` on one line.
pub fn save_prompt_overlay() -> Overlay {
    Overlay::Prompt(PromptOverlay {
        title: "SAVE A PROMPT".into(),
        text: String::new(),
        cursor: 0,
        kind: PromptKind::SavePrompt,
        subtitle: Some("name: text  ·  e.g.  review: Review the staged diff for bugs".into()),
    })
}

/// What a context menu was opened on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuTarget {
    /// An agent, named the way a route names one: which machine, which
    /// workspace on it, which pane.
    ///
    /// **All three, rather than the pane alone**, because BOOTH's fleet spans
    /// daemons and the menu it opens has to act on the row's own workspace —
    /// not on the tab you happen to be looking at. A pane id is only unique
    /// within one daemon, so the same number is a different agent on the next
    /// machine along, and "close agent" on a `gpu-box` row would have closed
    /// whatever happened to hold that id here.
    Agent {
        /// Index into the client's `daemons`, as [`AllAgentRow::daemon`] is.
        daemon: usize,
        workspace: SessionId,
        pane: PaneId,
    },
    Process(butai_protocol::PaneId),
    /// A workspace tab, by its index in the flattened tab list.
    Tab(usize),
    /// A tab belonging to a machine reached over ssh. Its one action is about
    /// the *host*: closing someone else's project from a context menu is not
    /// ours to do, but dropping the link is.
    RemoteTab(usize),
}

impl MenuTarget {
    /// The rows it offers, as `(label, destructive)`.
    ///
    /// One table, so the drawing and the dispatch below cannot disagree about
    /// how many rows there are or what order they are in.
    pub fn rows(self) -> Vec<(&'static str, bool)> {
        match self {
            // "others" and "all" mean *that agent's workspace*, wherever it is,
            // which is the same sentence on a rail — there the workspace is the
            // one you are in, and on BOOTH it is the one the row names.
            //
            // Fork first: it is the one row that makes something rather than
            // ending it, and it should not sit beside "close all agents".
            //
            // "Close agent" closes the helpers the agent started with it, the
            // way `x` does; the row after it is the one way to close an agent
            // and leave them running. Forks always stay.
            MenuTarget::Agent { .. } => vec![
                ("Fork agent", false),
                ("Close agent", false),
                ("Close agent, keep helpers", false),
                ("Close others", false),
                ("Close all agents", true),
            ],
            MenuTarget::Process(_) => vec![("Close", false), ("Restart", false)],
            MenuTarget::Tab(_) => vec![("Close workspace", true)],
            MenuTarget::RemoteTab(_) => vec![("Disconnect host", true)],
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            MenuTarget::Agent { .. } => "AGENT",
            MenuTarget::Process(_) => "PROCESS",
            MenuTarget::Tab(_) | MenuTarget::RemoteTab(_) => "WORKSPACE",
        }
    }
}

/// What a [`ListKind::Pick`] is choosing *for*.
///
/// The git-menu rows that need a second answer. Each is one list and one call;
/// the enum exists so the list knows what Enter means, and so adding a row is a
/// compile error until something handles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickTarget {
    /// Switch to a branch by name. Named here rather than reached through the
    /// branch picker, because the GIT page's cursor has already chosen one —
    /// the picker exists for the case where nothing has.
    Checkout,
    /// Undo a commit with a new one, and copy one onto this branch. Both take
    /// a revision rather than a branch, which is why they live beside the
    /// others rather than in the `g` menu's pickers.
    Revert,
    CherryPick,
    DeleteBranch,
    Merge,
    Rebase,
    StashPop,
    StashDrop,
    TagDelete,
    RemoteRemove,
    /// A worktree is a second checkout on another branch, and butai's model is
    /// already one workspace per directory — so this opens it *as a workspace*.
    OpenWorktree,
    RemoveWorktree,
}

impl PickTarget {
    /// The title its chooser wears.
    pub fn title(self) -> &'static str {
        match self {
            PickTarget::Checkout => "CHECKOUT",
            PickTarget::Revert => "REVERT",
            PickTarget::CherryPick => "CHERRY-PICK",
            PickTarget::DeleteBranch => "DELETE BRANCH",
            PickTarget::Merge => "MERGE",
            PickTarget::Rebase => "REBASE ONTO",
            PickTarget::StashPop => "POP STASH",
            PickTarget::StashDrop => "DROP STASH",
            PickTarget::TagDelete => "DELETE TAG",
            PickTarget::RemoteRemove => "REMOVE REMOTE",
            PickTarget::OpenWorktree => "OPEN WORKTREE",
            PickTarget::RemoveWorktree => "REMOVE WORKTREE",
        }
    }

    /// Whether choosing here destroys something, so it asks once more with the
    /// chosen row named — which is the only point at which the question can say
    /// *what* is about to go. The menu's own destructive rows ask before their
    /// picker for the opposite reason: there, nothing is chosen yet.
    pub fn destroys(self) -> bool {
        matches!(
            self,
            PickTarget::DeleteBranch
                | PickTarget::StashDrop
                | PickTarget::TagDelete
                | PickTarget::RemoteRemove
                | PickTarget::RemoveWorktree
        )
    }
}

/// The virtual rows a browse list starts with — the ones that are not
/// directories. Constants because the drawing and the dispatch both have to
/// agree on their wording, and a row that stops matching its own literal is a
/// row that silently becomes a folder called `[open this folder]`.
pub const BROWSE_OPEN: &str = "[open this folder]";
/// Make a directory here and step into it. A project that does not exist yet is
/// the ordinary case for "open a workspace" — it was the one case that sent you
/// out to a shell for `mkdir` and back.
pub const BROWSE_NEW: &str = "[new folder]";
pub const BROWSE_UP: &str = "..";

impl ListOverlay {
    pub fn move_sel(&mut self, delta: isize) {
        if self.items.is_empty() {
            self.sel = 0;
            return;
        }
        let next = self.sel as isize + delta;
        self.sel = next.clamp(0, self.items.len() as isize - 1) as usize;
    }

    /// What the chosen row *means* — its value when it has one, otherwise what
    /// it says.
    pub fn chosen(&self) -> Option<&str> {
        if let Some(values) = &self.values {
            return values.get(self.sel).map(String::as_str);
        }
        self.chosen_label()
    }

    /// What the chosen row says, for a question that has to name it.
    pub fn chosen_label(&self) -> Option<&str> {
        self.items.get(self.sel).map(String::as_str)
    }
}

/// Which rail section the keyboard is in. Client-owned: each client has its own
/// cursor, exactly as the Mac and web clients do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Agents,
    Processes,
    Changes,
    /// BOOTH's FLEET list — every agent on every connected machine. Reachable
    /// only on that page, which is the only place the list is drawn.
    AllAgents,
    /// The GIT page's REFS list. Reachable only while that page is up, the way
    /// `AllAgents` is reachable only on BOOTH.
    Refs,
    /// The GIT page's commit graph.
    History,
    Stage,
}

/// What BOOTH has folded away, and which machines have their gauges out.
///
/// **Keyed by name, not by position.** A daemon's index in the connection list
/// moves when an earlier host drops, and folding by index would hand the fold
/// belonging to the machine that went away to whichever one took its slot.
///
/// **And projects by folder, not by workspace id.** A daemon numbers its
/// workspaces afresh every time it starts, so a fold kept by id would come back
/// on somebody else's project. These are the `[views]` keys, and `[booth]`
/// remembers them, so the tree opens the way it was left. The gauges are not
/// remembered.
#[derive(Debug, Clone, Default)]
pub struct Folds {
    /// Machines whose projects are hidden, by label.
    machines: BTreeSet<String>,
    /// Projects whose agents are hidden, by [`crate::views::key`]: the machine,
    /// then the folder.
    spaces: BTreeSet<String>,
    /// Projects whose worktrees are hidden, by machine and the repository's
    /// key, spelled the same way.
    projects: BTreeSet<String>,
    /// Machines showing their whole SYSTEM gauge stack in COMPUTE, by label.
    ///
    /// The inverse sense of the other two: a machine is a summary row until it
    /// is asked for, because the column's job is choosing between machines and
    /// the gauges are what you look at once you have chosen.
    expanded: BTreeSet<String>,
    /// COMPUTE's `cluster` block is down to its one row. Remembered, where the
    /// machines' gauges are not: it starts open, so a fold that was forgotten
    /// would have to be made again every start.
    cluster: bool,
}

impl Folds {
    pub fn machine_folded(&self, label: &str) -> bool {
        self.machines.contains(label)
    }

    /// The folds `[booth]` holds.
    pub fn from_config(c: &crate::config::BoothConfig) -> Self {
        let set = |v: &[String]| v.iter().cloned().collect();
        Folds {
            machines: set(&c.folded_machines),
            spaces: set(&c.folded),
            projects: set(&c.folded_projects),
            expanded: BTreeSet::new(),
            cluster: c.folded_cluster,
        }
    }

    /// What of this is remembered, under the `[booth]` key each is kept in.
    pub fn remembered(&self) -> [(&'static str, &BTreeSet<String>); 3] {
        [
            ("folded_machines", &self.machines),
            ("folded_projects", &self.projects),
            ("folded", &self.spaces),
        ]
    }

    pub fn space_folded(&self, machine: &str, cwd: &str) -> bool {
        self.spaces.contains(&crate::views::key(Some(machine), cwd))
    }

    pub fn project_folded(&self, machine: &str, key: &str) -> bool {
        self.projects.contains(&crate::views::key(Some(machine), key))
    }

    pub fn toggle_project(&mut self, machine: &str, key: &str) {
        toggle(&mut self.projects, crate::views::key(Some(machine), key));
    }

    pub fn machine_expanded(&self, label: &str) -> bool {
        self.expanded.contains(label)
    }

    pub fn toggle_machine(&mut self, label: &str) {
        toggle(&mut self.machines, label.to_string());
    }

    pub fn toggle_space(&mut self, machine: &str, cwd: &str) {
        toggle(&mut self.spaces, crate::views::key(Some(machine), cwd));
    }

    pub fn toggle_expanded(&mut self, label: &str) {
        toggle(&mut self.expanded, label.to_string());
    }

    pub fn cluster_folded(&self) -> bool {
        self.cluster
    }

    pub fn toggle_cluster(&mut self) {
        self.cluster = !self.cluster;
    }

    /// Fold every project, or open every project — whichever leaves more of the
    /// fleet visible than it is now. The DIFF page's `Z`, against a two-level
    /// tree: it folds *projects* and leaves the machines open, because that is
    /// the reading the key exists for — every machine, every project, what is
    /// running in each, in one screen. Folding the machines as well would hide
    /// the projects it is there to show you.
    pub fn toggle_all_spaces(&mut self, every: &[String]) {
        if every.iter().all(|k| self.spaces.contains(k)) {
            self.spaces.clear();
        } else {
            self.spaces = every.iter().cloned().collect();
        }
        self.machines.clear();
        self.projects.clear();
    }
}

fn toggle<T: Ord>(set: &mut BTreeSet<T>, key: T) {
    if set.contains(&key) {
        set.remove(&key);
    } else {
        set.insert(key);
    }
}

/// How BOOTH's fleet orders the projects on each machine and the chats in each
/// project — and so how the tab bar orders its chips, which follow the fleet.
///
/// Machines keep their own order (`local`, then by name) in every one of them:
/// a machine is where things are, and the tree is read from it down.
///
/// **None of them moves a row on its own.** [`booth_rows`] explains why a list
/// re-sorted live by urgency was measured and rejected, and that still holds:
/// `needs you` is a ranking taken when you pick it, and every other order
/// reads only what does not change while you look — names, start times, roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FleetOrder {
    /// Projects as they were opened, chats as they were started.
    #[default]
    Tree,
    /// What asks for you first: asking, crashed, landed, working, then the
    /// rest. Taken once, when picked; pick it again to re-rank.
    NeedsYou,
    /// The most recently started chat first, and its project with it.
    Newest,
    /// Projects and chats by name.
    Name,
    /// `lead`, `worker`, `watch`, `loop`, other roles, then chats with none.
    Role,
    /// Your own order: `J` and `K` move the row under the cursor.
    Custom,
}

impl FleetOrder {
    /// Every order, in the order the menu offers them.
    pub const ALL: [FleetOrder; 6] = [
        FleetOrder::Tree,
        FleetOrder::NeedsYou,
        FleetOrder::Newest,
        FleetOrder::Name,
        FleetOrder::Role,
        FleetOrder::Custom,
    ];

    /// The word on the FLEET border and in the menu.
    pub fn label(self) -> &'static str {
        match self {
            FleetOrder::Tree => "tree",
            FleetOrder::NeedsYou => "needs you",
            FleetOrder::Newest => "newest",
            FleetOrder::Name => "a-z",
            FleetOrder::Role => "role",
            FleetOrder::Custom => "custom",
        }
    }

    /// The order a [`label`](Self::label) names, as `[booth] order` stores it.
    pub fn from_label(label: &str) -> Option<FleetOrder> {
        FleetOrder::ALL.into_iter().find(|o| o.label() == label)
    }

    /// What the menu says it does.
    pub fn about(self) -> &'static str {
        match self {
            FleetOrder::Tree => "as opened and started",
            FleetOrder::NeedsYou => "asking and news first, ranked now",
            FleetOrder::Newest => "the latest chat first",
            FleetOrder::Name => "by name",
            FleetOrder::Role => "lead, worker, watch, loop",
            FleetOrder::Custom => "yours: J and K move a row",
        }
    }
}

/// An order written down: projects by machine label and id, chats by machine
/// label, workspace id and pane. Anything not in it goes after what is, in
/// tree order, so a project opened since keeps a place rather than vanishing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ranking {
    pub spaces: Vec<(String, SessionId)>,
    pub agents: Vec<(String, SessionId, PaneId)>,
    /// Which of `spaces` are worktrees of a project drawn as one, by its key —
    /// they move together, and among themselves.
    pub trees: Vec<((String, SessionId), String)>,
}

impl Ranking {
    /// The order `rows` are in, written down. Pass rows built with nothing
    /// folded, or the folded ones lose their place.
    pub fn of(rows: &[BoothRow<'_>], machines: &[MachineRow<'_>]) -> Ranking {
        let mut out = Ranking::default();
        for row in rows {
            match row {
                BoothRow::Space { space, machine, tree, .. } => {
                    out.spaces.push((machine.to_string(), space.id));
                    if let Some(c) = space.checkout.filter(|_| *tree) {
                        out.trees.push(((machine.to_string(), space.id), c.key.clone()));
                    }
                }
                BoothRow::Agent { row, .. } => {
                    let machine = machines.get(row.daemon).map_or("", |m| m.label);
                    out.agents.push((machine.to_string(), row.workspace_id, row.agent.pane));
                }
                BoothRow::Machine { .. } | BoothRow::Project { .. } | BoothRow::Closed { .. } => {}
            }
        }
        out
    }

    fn tree_key(&self, i: usize) -> Option<&str> {
        self.trees.iter().find(|(s, _)| *s == self.spaces[i]).map(|(_, k)| k.as_str())
    }

    /// Moves a whole project — one workspace, or every worktree of one — past
    /// its neighbour on the same machine.
    fn nudge_project(&mut self, machine: &str, id: SessionId, delta: isize) -> bool {
        let mut units: Vec<Vec<usize>> = Vec::new();
        for i in 0..self.spaces.len() {
            let same = |u: &Vec<usize>| {
                self.spaces[u[0]].0 == self.spaces[i].0
                    && self.tree_key(i).is_some()
                    && self.tree_key(u[0]) == self.tree_key(i)
            };
            match units.iter_mut().find(|u| same(u)) {
                Some(u) => u.push(i),
                None => units.push(vec![i]),
            }
        }
        let me = |u: &Vec<usize>| {
            u.iter().any(|&i| self.spaces[i].0 == machine && self.spaces[i].1 == id)
        };
        let Some(at) = units.iter().position(me) else { return false };
        let here = |u: &Vec<usize>| self.spaces[u[0]].0 == machine;
        let to = if delta < 0 {
            (0..at).rev().find(|&u| here(&units[u]))
        } else {
            (at + 1..units.len()).find(|&u| here(&units[u]))
        };
        let Some(to) = to else { return false };
        units.swap(at, to);
        self.spaces = units.concat().into_iter().map(|i| self.spaces[i].clone()).collect();
        true
    }

    fn space_at(&self, machine: &str, id: SessionId) -> usize {
        self.spaces.iter().position(|(m, s)| m == machine && *s == id).unwrap_or(usize::MAX)
    }

    fn agent_at(&self, machine: &str, ws: SessionId, pane: PaneId) -> usize {
        self.agents
            .iter()
            .position(|(m, w, p)| m == machine && *w == ws && *p == pane)
            .unwrap_or(usize::MAX)
    }

    /// Moves the project or chat at `row` past its neighbour in the direction
    /// of `delta`, among its own siblings only. False when there is none.
    pub fn nudge(&mut self, row: &BoothRow<'_>, machines: &[MachineRow<'_>], delta: isize) -> bool {
        let step = |len: usize, i: usize, same: &dyn Fn(usize) -> bool| -> Option<usize> {
            let mut j = i;
            loop {
                j = if delta < 0 { j.checked_sub(1)? } else { j + 1 };
                if j >= len {
                    return None;
                }
                if same(j) {
                    return Some(j);
                }
            }
        };
        match row {
            BoothRow::Space { space, machine, tree: false, .. }
            | BoothRow::Project { space, machine, .. } => {
                self.nudge_project(machine, space.id, delta)
            }
            // Among its project's worktrees. The main checkout stays first.
            BoothRow::Space { space, machine, .. } => {
                let main = space.checkout.map(|c| c.is_main);
                let Some(i) = self.spaces.iter().position(|(m, s)| m == machine && *s == space.id)
                else {
                    return false;
                };
                if main == Some(true) {
                    return false;
                }
                let key = self.tree_key(i);
                let Some(j) = step(self.spaces.len(), i, &|j| {
                    self.spaces[j].0 == *machine && self.tree_key(j) == key
                }) else {
                    return false;
                };
                self.spaces.swap(i, j);
                true
            }
            BoothRow::Agent { row, .. } => {
                let machine = machines.get(row.daemon).map_or("", |m| m.label);
                let key = (machine.to_string(), row.workspace_id, row.agent.pane);
                let Some(i) = self.agents.iter().position(|a| *a == key) else { return false };
                let agents = &self.agents;
                let Some(j) =
                    step(agents.len(), i, &|j| agents[j].0 == key.0 && agents[j].1 == key.1)
                else {
                    return false;
                };
                self.agents.swap(i, j);
                true
            }
            BoothRow::Machine { .. } | BoothRow::Closed { .. } => false,
        }
    }
}

/// The fleet's order and the rankings two of its orders read.
///
/// In the [`View`] with the folds. The order itself is remembered as `[booth]
/// order`; the rankings are not, because they name projects and chats by the
/// ids a daemon hands out fresh each time it starts.
#[derive(Debug, Clone, Default)]
pub struct Arrange {
    pub order: FleetOrder,
    /// What `J`/`K` have made. Kept when you switch away, so coming back to
    /// `custom` finds your order where you left it.
    pub custom: Ranking,
    /// The `needs you` ranking, as it was when that order was picked.
    pub snapshot: Ranking,
}

impl Arrange {
    fn sort_spaces(&self, machine: &str, spaces: &mut [&SpaceRow<'_>]) {
        match self.order {
            FleetOrder::Tree => {}
            FleetOrder::Name => spaces.sort_by_cached_key(|s| s.name.to_lowercase()),
            FleetOrder::Newest => spaces.sort_by_key(|s| {
                std::cmp::Reverse(s.agents.iter().map(|a| a.agent.started_ms).max().unwrap_or(0))
            }),
            FleetOrder::Role => spaces.sort_by_key(|s| {
                s.agents.iter().map(|a| role_rank(a.agent)).min().unwrap_or(u8::MAX)
            }),
            FleetOrder::NeedsYou => spaces.sort_by_key(|s| self.snapshot.space_at(machine, s.id)),
            FleetOrder::Custom => spaces.sort_by_key(|s| self.custom.space_at(machine, s.id)),
        }
    }

    /// `idx` are indices into `space.agents`, in tree order on the way in.
    fn sort_agents(&self, machine: &str, space: &SpaceRow<'_>, idx: &mut [usize]) {
        let a = |i: usize| space.agents[i].agent;
        match self.order {
            FleetOrder::Tree => {}
            FleetOrder::Name => idx.sort_by_cached_key(|&i| agent_name(&a(i).title).to_lowercase()),
            FleetOrder::Newest => idx.sort_by_key(|&i| std::cmp::Reverse(a(i).started_ms)),
            FleetOrder::Role => idx.sort_by_key(|&i| role_rank(a(i))),
            FleetOrder::NeedsYou => {
                idx.sort_by_key(|&i| self.snapshot.agent_at(machine, space.id, a(i).pane))
            }
            FleetOrder::Custom => {
                idx.sort_by_key(|&i| self.custom.agent_at(machine, space.id, a(i).pane))
            }
        }
    }

    /// Ranks the fleet by what needs you, now, for `needs you` to read.
    pub fn rank_needs(&mut self, spaces: &[SpaceRow<'_>], machines: &[MachineRow<'_>]) {
        let key = |a: &AgentDto| (need_rank(a).unwrap_or(8), a.state != AgentState::Working);
        let mut ranked: Vec<(_, (String, SessionId))> = Vec::new();
        let mut agents: Vec<(_, (String, SessionId, PaneId))> = Vec::new();
        for (n, s) in spaces.iter().enumerate() {
            let machine = machines.get(s.daemon).map_or("", |m| m.label).to_string();
            let best = s.agents.iter().map(|a| key(a.agent)).min().unwrap_or((9, true));
            ranked.push(((best, n), (machine.clone(), s.id)));
            for (i, a) in s.agents.iter().enumerate() {
                agents.push(((key(a.agent), n, i), (machine.clone(), s.id, a.agent.pane)));
            }
        }
        ranked.sort_by_key(|(k, _)| *k);
        agents.sort_by_key(|(k, _)| *k);
        self.snapshot = Ranking {
            trees: Vec::new(),
            spaces: ranked.into_iter().map(|(_, s)| s).collect(),
            agents: agents.into_iter().map(|(_, a)| a).collect(),
        };
    }
}

/// Where a chat's role puts it under [`FleetOrder::Role`].
fn role_rank(a: &AgentDto) -> u8 {
    match a.role.as_deref() {
        Some("lead") => 0,
        Some("worker") => 1,
        Some("watch") => 2,
        Some("loop") => 3,
        Some(_) => 4,
        None => 5,
    }
}

/// Everything about the view that belongs to *this* client — where the cursor
/// is, what it is looking at, how wide it made the rails.
///
/// None of it reaches the daemon. That is the point: an arrow key moves this and
/// repaints locally, with no round trip, and two clients on one workspace no
/// longer have to agree about a selection neither of them can see.
#[derive(Debug, Clone)]
pub struct View {
    pub focus: Focus,
    pub agent_sel: usize,
    pub proc_sel: usize,
    pub changes_sel: usize,
    /// Cursor in BOOTH's FLEET list, as an index into the **visible** row list
    /// [`booth_rows`] builds — machines and projects included, folded-away rows
    /// excluded.
    ///
    /// It counted agents only, back when a header was a thing you could not put
    /// a cursor on. Starting a session belongs to a project and going somewhere
    /// belongs to a project, so the cursor has to be able to sit on one — and
    /// the agent under the cursor is *derived* from the row rather than tracked
    /// beside it, because two indices that have to agree are two indices that
    /// eventually do not. [`booth_selected`] and [`booth_preview`] are the only
    /// two readings of it.
    pub booth_sel: usize,
    /// The fleet row at the top of BOOTH's list. Kept, not derived from the
    /// cursor: derived, it pinned the cursor to the bottom line and slid the
    /// whole list under it in both directions. Kept, the list moves only when
    /// the cursor comes within [`FLEET_MARGIN`] of an edge, and the wheel can
    /// move it without moving the cursor at all. [`fleet_first`] follows the
    /// cursor and [`fleet_top`] is what the drawing and the pointer read.
    pub booth_first: usize,
    /// The cursor `booth_first` last followed. The list follows the cursor
    /// only once it has moved, so a wheel that scrolled the cursor out of view
    /// is not undone by the next frame.
    pub booth_followed: usize,
    /// The pane the rails' cursor last followed onto the stage, by workspace.
    /// When the stage moves to a different pane — a new agent, a pane chosen
    /// from somewhere other than the rail — the cursor moves to its row, so
    /// `x` acts on the chat you are looking at rather than on a row the cursor
    /// was left on. See `sync_rail_cursor`.
    pub stage_followed: Option<(SessionId, PaneId)>,
    /// What BOOTH has folded away, and which machines are showing their gauges.
    pub folds: Folds,
    /// Agents on the AGENTS rail whose helpers are folded away, by workspace
    /// and pane — see [`rail_agents`].
    ///
    /// Workspace and pane rather than the pane alone, because a pane id is only
    /// unique on its own daemon. Two machines can still both have a workspace 1
    /// holding a pane 5, and folding one would fold the other; that costs a
    /// keystroke to undo, which is why it is not keyed any harder.
    pub agent_folds: BTreeSet<(SessionId, PaneId)>,
    /// How the fleet, and the tab bar after it, is ordered.
    pub arrange: Arrange,
    /// The tab bar's chips in the fleet's order, as indices into the tab list.
    /// Kept in step by the client before each frame; a list of the wrong length
    /// reads as the plain order (see [`tab_order`]).
    pub tab_order: Vec<usize>,
    /// For every tab, the one in [`tab_order`](Self::tab_order) whose chip
    /// stands for it. See [`project_chips`].
    pub tab_chip: Vec<usize>,
    /// The worktree each project was last looked at in, by machine and
    /// repository: where its chip takes you back to.
    pub last_tree: BTreeMap<String, String>,
    /// The worktrees of the project on screen, when more than one is open, and
    /// how many more are on disk. Kept in step before each frame; see
    /// [`rail_trees`].
    pub rail_trees: Vec<RailTree>,
    pub rail_closed: usize,
    /// The workspace the rail last listed, and how many rows were above its
    /// agents: what keeps the cursor on its row when the list changes shape.
    pub rail_at: Option<(SessionId, usize)>,
    /// The tab of the project under BOOTH's cursor. The tab bar scrolls to it
    /// and marks it while BOOTH is up, without leaving BOOTH.
    pub booth_tab: Option<usize>,
    pub(crate) fleet_clicks: crate::hit::FleetClicks,
    /// How fast a held `j`/`k` is going, and how fast the wheel is spinning —
    /// see [`crate::scroll`]. Two, because they are two gestures: a spin
    /// that ends as a key is pressed should not hand the key its speed.
    pub(crate) key_scroll: crate::scroll::Momentum,
    pub(crate) wheel_scroll: crate::scroll::Momentum,
    /// BOOTH's key card is up: [`FLEET_KEYS_LABEL`] or `?` on the fleet.
    pub booth_keys: bool,
    /// The workbench's key card is up: `?` on the workbench. One screen of
    /// the keys that matter; `?` again opens the full reference. See
    /// [`crate::keycard::KEY_CARD`].
    pub keys_card: bool,
    /// The last key was the `g` that opened the git menu, so a `g`, `t` or
    /// `T` straight after it is vim's `gg` / `gt` / `gT` rather than a key
    /// for the menu.
    pub g_chord: bool,
    /// `ctrl-\` went to the stage's keyboard and is being held, in case the
    /// next key is `ctrl-n` — neovim's way out of a terminal, and this one.
    pub term_escape: bool,
    pub zen: bool,
    pub geom: RailGeom,
    /// Which interfaces the SYSTEM rail draws. Read from `[ui] net` and held
    /// beside `geom` because it is the same kind of thing: a configured shape
    /// for the chrome that every page has to agree about.
    pub net: NetSelect,
    /// Which mounts the SYSTEM rail draws, from `[ui] disks`. Beside `net` for
    /// the same reason.
    pub disks: DiskSelect,
    /// Whether the painter marks a URL up as a hyperlink for the terminal it is
    /// drawing on, from `[ui] links`. Here with the other two because it is the
    /// same kind of thing: a configured fact about the chrome that the drawing
    /// has to read on every frame.
    pub links: bool,
    pub glyphs: crate::glyphs::Glyphs,
    /// Which workspace's tab is active.
    pub tab: usize,
    /// Animation phases: the slow one drives marquees, the fast one sprites.
    pub tick: u64,
    pub fast_tick: u64,
    /// A transient message for the footer.
    pub flash: Option<String>,
    /// The modal on top, if any.
    pub overlay: Option<Overlay>,
    /// Which full-screen view is showing.
    pub page: Page,
    /// First machine drawn in the BOOTH page's compute column.
    ///
    /// Its own offset rather than a cursor, because the column has nothing to
    /// select: it is read, not walked, so the wheel moves it and `j`/`k` stay
    /// with the fleet list where the selection lives.
    ///
    /// Still counted in machines rather than rows, so an expanded machine's
    /// gauges cannot be scrolled to start halfway down the stack — the rule
    /// that put a GPU under the wrong name.
    pub booth_compute_scroll: usize,
    /// The reading COMPUTE's machines show in place of each one's busiest: the
    /// cluster gauge that was pressed.
    pub cluster_pick: Option<cluster::Reading>,
    /// A destructive git-menu row waiting on its confirm box.
    pub pending_menu_action: Option<crate::git_menu::GitAction>,
    /// The one the box was answered "yes" to, so the second pass through
    /// carries it out rather than asking again.
    pub confirmed_menu_action: Option<crate::git_menu::GitAction>,
    /// In LAYOUT mode, holding the geometry it was entered with — so leaving
    /// knows whether anything actually moved and only then writes the file.
    pub layout: Option<RailGeom>,
    /// A rail border or section divider that is being dragged, from the press
    /// that grabbed it until the button comes up.
    pub rail_drag: Option<RailDrag>,
    /// BOOTH's column widths where the pointer has set them.
    pub booth_w: BoothWidths,
    /// A BOOTH column border that is being dragged, until the button comes up.
    pub booth_drag: Option<BoothHandle>,
    /// The width of the DOCKER and GIT pages' list columns where the pointer has
    /// set one, and the split being dragged.
    pub docker_w: Option<u16>,
    pub git_w: Option<u16>,
    pub split_drag: Option<Page>,
    /// A workspace tab that is being dragged to a new place in the bar: the
    /// daemon it lives on and its id, from the press on its chip until release.
    pub tab_drag: Option<(usize, SessionId)>,
    /// The agent the AGENTS `+` spawns without asking, when one is pinned.
    ///
    /// On the view because the button's *label* names it: a pinned button
    /// spawns on a single click, and the label is the only place the user can
    /// see what that click is about to do.
    pub pinned_agent: Option<String>,
    /// Which pane this client is looking at, when it has chosen one.
    ///
    /// `None` follows the workspace's own default, which is what a fresh attach
    /// wants. Choosing a row overrides it *for this client only* — the stage is
    /// a viewport, not a property of the workspace, and two people looking at
    /// one project should be able to look at different panes in it. The daemon
    /// still keeps a `stage` per workspace; phase 4a is where that goes.
    pub staged: Option<butai_protocol::PaneId>,
    /// The prefix key as it reads on screen — `^B`. Held rather than derived
    /// because it is configurable, and both the footer and the help list would
    /// otherwise print a marker that is a lie on a changed one.
    pub prefix: String,
    /// The prefix has been pressed and the next key is a binding.
    ///
    /// Client state now, and it always should have been: the daemon kept one of
    /// these per connected client, which is a keyboard mode — about as far from
    /// "state a server holds" as interface state gets.
    pub prefix_armed: bool,
    /// Which machine a browse-and-open goes to, once the picker has answered.
    ///
    /// `None` means "the tab's own", which is the answer on every
    /// single-machine client — there the question is never asked at all.
    pub browse_daemon: Option<usize>,
    /// What the SYSTEM section is holding, in drawing order — see
    /// [`system_gauges`].
    ///
    /// The list rather than a count, because hit testing has to name what was
    /// clicked and "the last one is the network, unless it is a GPU" is not
    /// recoverable from a number. Kept on the view because the section's height
    /// depends on it and both the drawing and the hit testing take their
    /// geometry from here: a rail drawn for four gauges and clicked as if it
    /// had three is how a pointer lands two rows off.
    pub gauges: Vec<Gauge>,
    /// The template prompts from `[[prompts]]`, in file order. On the view so
    /// the picker can be opened and answered without a trip through the loop.
    pub prompts: Vec<crate::config::PromptTemplate>,
    /// `[[roles]]`: roles of your own, which the agent picker lists as presets
    /// beside the prompts that carry a role.
    pub roles: Vec<crate::roles::RoleDef>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            // The stage, not a rail. A workbench that opens with the keyboard
            // pointed at the AGENTS list turns the first thing you type into
            // commands: `echo $PATH` starts by opening the agent picker on the
            // `a` and spawning something on the `e`. The daemon opened on the
            // stage for exactly this reason, and Alt-Esc is how you leave it.
            focus: Focus::Stage,
            agent_sel: 0,
            proc_sel: 0,
            changes_sel: 0,
            booth_sel: 0,
            folds: Folds::default(),
            agent_folds: BTreeSet::new(),
            arrange: Arrange::default(),
            tab_order: Vec::new(),
            tab_chip: Vec::new(),
            last_tree: BTreeMap::new(),
            rail_trees: Vec::new(),
            rail_closed: 0,
            rail_at: None,
            booth_tab: None,
            fleet_clicks: crate::hit::FleetClicks::default(),
            key_scroll: crate::scroll::Momentum::default(),
            wheel_scroll: crate::scroll::Momentum::default(),
            booth_keys: false,
            keys_card: false,
            g_chord: false,
            term_escape: false,
            zen: false,

            net: NetSelect::default(),
            disks: DiskSelect::default(),
            links: true,
            glyphs: crate::glyphs::Glyphs::default(),
            geom: crate::chrome::default_geom(),
            tab: 0,
            tick: 0,
            fast_tick: 0,
            flash: None,
            overlay: None,
            page: Page::default(),
            booth_compute_scroll: 0,
            cluster_pick: None,
            booth_first: 0,
            booth_followed: 0,
            stage_followed: None,
            pending_menu_action: None,
            confirmed_menu_action: None,
            layout: None,
            rail_drag: None,
            booth_w: BoothWidths::default(),
            booth_drag: None,
            docker_w: None,
            git_w: None,
            split_drag: None,
            tab_drag: None,
            pinned_agent: None,
            staged: None,
            prefix: "^B".into(),
            prefix_armed: false,
            browse_daemon: None,
            // CPU and RAM: what every machine has before the daemon has said
            // anything about GPUs or interfaces. The real list arrives with the
            // first telemetry and the rail grows into it.
            gauges: vec![Gauge::Cpu, Gauge::Ram],
            prompts: Vec::new(),
            roles: Vec::new(),
        }
    }
}

/// The palette, resolved once into ratatui colours.
#[derive(Debug, Clone)]
pub struct Theme {
    pub ground: Color,
    pub surface: Color,
    pub selection: Color,
    pub ink: Color,
    pub muted: Color,
    pub faint: Color,
    pub rule: Color,
    pub rule_focus: Color,
    pub accent: Color,
    pub info: Color,
    pub ok: Color,
    pub attention: Color,
    pub danger: Color,
    pub machine: Color,
    pub machine_band: Color,
    pub project: Color,
    pub project_band: Color,
    pub worktree: Color,
    pub status_bg: Color,
    pub status_fg: Color,
}

fn to_ratatui(c: ThemeColor) -> Color {
    match c {
        ThemeColor::Default => Color::Reset,
        ThemeColor::Ansi(n) => Color::Indexed(n),
        ThemeColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

impl Theme {
    pub fn from_palette(p: &Palette) -> Self {
        Self {
            ground: to_ratatui(p.ground),
            surface: to_ratatui(p.surface),
            selection: to_ratatui(p.selection),
            ink: to_ratatui(p.ink),
            muted: to_ratatui(p.muted),
            faint: to_ratatui(p.faint),
            rule: to_ratatui(p.rule),
            rule_focus: to_ratatui(p.rule_focus),
            accent: to_ratatui(p.accent),
            info: to_ratatui(p.info),
            ok: to_ratatui(p.ok),
            attention: to_ratatui(p.attention),
            danger: to_ratatui(p.danger),
            machine: to_ratatui(p.machine),
            machine_band: to_ratatui(p.machine_band),
            project: to_ratatui(p.project),
            project_band: to_ratatui(p.project_band),
            worktree: to_ratatui(p.worktree),
            status_bg: to_ratatui(p.status_bg),
            status_fg: to_ratatui(p.status_fg),
        }
    }

    /// Resolve a semantic role from the shared row model.
    pub fn role(&self, role: Role) -> Color {
        match role {
            Role::Ink => self.ink,
            Role::Faint => self.faint,
            Role::Ok => self.ok,
            Role::Info => self.info,
            Role::Attention => self.attention,
            Role::Danger => self.danger,
            Role::Accent => self.accent,
        }
    }

    fn border(&self, focused: bool) -> Color {
        if focused {
            self.rule_focus
        } else {
            self.rule
        }
    }

    fn row_bg(&self, cursor: bool) -> Color {
        if cursor {
            self.selection
        } else {
            self.ground
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::from_palette(&crate::theme::BLUEPRINT_DARK)
    }
}

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

fn to_rect(r: LRect) -> Rect {
    Rect::new(r.x, r.y, r.width, r.height)
}

/// Write `s` at `(x, y)`, stopping at `bound`.
///
/// Advances one column per `char`, which is what the frame encoding expects —
/// see the note in `butai_core::chrome` about single-cell glyphs.
pub(crate) fn put_str(buf: &mut Buffer, x: u16, y: u16, s: &str, bound: u16, style: Pen) {
    for (cx, ch) in (x..).zip(s.chars()) {
        if cx >= bound {
            break;
        }
        if let Some(cell) = buf.cell_mut((cx, y)) {
            cell.set_char(ch);
            cell.set_fg(style.fg);
            cell.set_bg(style.bg);
            if style.bold {
                cell.set_style(Style::default().add_modifier(Modifier::BOLD));
            }
        }
    }
}

/// Foreground, background and weight for one run of text.
///
/// A struct rather than three positional arguments because every call site was
/// passing the same trio and reading `put_str(.., a, b, false)` told you nothing
/// about which colour was which.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pen {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
}

impl Pen {
    fn new(fg: Color, bg: Color) -> Self {
        Self { fg, bg, bold: false }
    }
}

/// A single-line box with a label let into its top border.
fn draw_box(buf: &mut Buffer, r: LRect, label: &str, color: Color, bg: Color) {
    if r.width < 2 || r.height < 2 {
        return;
    }
    let (x0, y0) = (r.x, r.y);
    let (x1, y1) = (r.x + r.width - 1, r.y + r.height - 1);
    for x in x0..=x1 {
        put_str(buf, x, y0, "─", x1 + 1, Pen::new(color, bg));
        put_str(buf, x, y1, "─", x1 + 1, Pen::new(color, bg));
    }
    for y in y0..=y1 {
        put_str(buf, x0, y, "│", x0 + 1, Pen::new(color, bg));
        put_str(buf, x1, y, "│", x1 + 1, Pen::new(color, bg));
    }
    put_str(buf, x0, y0, "┌", x0 + 1, Pen::new(color, bg));
    put_str(buf, x1, y0, "┐", x1 + 1, Pen::new(color, bg));
    put_str(buf, x0, y1, "└", x0 + 1, Pen::new(color, bg));
    put_str(buf, x1, y1, "┘", x1 + 1, Pen::new(color, bg));
    if !label.is_empty() && r.width > 4 {
        let text = ellipsize(label, r.width.saturating_sub(4) as usize);
        put_str(buf, x0 + 1, y0, &text, x1, Pen::new(color, bg));
    }
}

/// A labelled separator row inside a box.
fn draw_section_sep(buf: &mut Buffer, r: LRect, y: u16, label: &str, color: Color, bg: Color) {
    if r.width < 2 {
        return;
    }
    let x1 = r.x + r.width - 1;
    for x in r.x..=x1 {
        put_str(buf, x, y, "─", x1 + 1, Pen::new(color, bg));
    }
    put_str(buf, r.x, y, "├", r.x + 1, Pen::new(color, bg));
    put_str(buf, x1, y, "┤", x1 + 1, Pen::new(color, bg));
    if !label.is_empty() && r.width > 4 {
        let text = ellipsize(label, r.width.saturating_sub(4) as usize);
        put_str(buf, r.x + 1, y, &text, x1, Pen::new(color, bg));
    }
}

/// Copy `src` into `dst` at `at`. How a streamed pane lands on the stage.
pub fn blit(dst: &mut Buffer, src: &Buffer, at: Rect) {
    for y in 0..src.area.height.min(at.height) {
        for x in 0..src.area.width.min(at.width) {
            let Some(from) = src.cell((src.area.x + x, src.area.y + y)).cloned() else { continue };
            if let Some(to) = dst.cell_mut((at.x + x, at.y + y)) {
                *to = from;
            }
        }
    }
}

/// Human-readable age for a connection that has been down `secs` seconds.
///
/// Seconds up to a minute, then minutes, then hours. The number is the whole
/// reason the notice is worth reading — "4s" and "40m" call for completely
/// different reactions — so it stays legible rather than becoming "a while".
fn down_for(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// The lines of the stage's disconnected notice, widest first in the caller's
/// hands rather than this one's.
///
/// Split out from the drawing so the wording is testable without a `Buffer`:
/// what this says is the whole feature, and asserting on it is how "reconnecting
/// to a machine" cannot silently become "the pane exited".
fn stage_down_lines(down: &StageDown, tick: u64) -> Vec<(String, bool)> {
    let spin = model::SPINNER[(tick as usize) % model::SPINNER.len()];
    let who = match down.host {
        Some(host) => format!("{host} went away"),
        // No host badge means the local daemon, and there is no machine name to
        // print — "localhost went away" would be a stranger sentence than the
        // situation deserves.
        None => "the daemon went away".to_string(),
    };
    let mut lines = vec![(format!("{spin}  {who}"), true)];
    lines.push((format!("reconnecting — down {}", down_for(down.secs)), false));
    if down.has_frame {
        lines.push(("what is behind this is its last frame".to_string(), false));
    }
    lines
}

/// Draw the "this machine went away" notice over the stage.
///
/// **Called after the pane is blitted, not with the rest of the chrome.** The
/// cells it dims and covers are the pane's, so drawing it earlier would put the
/// photograph on top of the notice explaining that it is one — the same
/// ordering trap `compose` documents for the overlay layer.
///
/// The dimming is the larger half of the message and the cheaper one: a screen
/// flattened to one faint colour is legibly inert at a glance, from across the
/// room, without reading a word of the card.
pub fn draw_stage_down(buf: &mut Buffer, area: Rect, down: &StageDown, theme: &Theme, tick: u64) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_fg(theme.faint);
                cell.set_bg(theme.ground);
                cell.set_style(Style::default());
            }
        }
    }

    let lines = stage_down_lines(down, tick);
    let text_w = lines.iter().map(|(s, _)| s.chars().count()).max().unwrap_or(0) as u16;
    // Two columns of padding each side, plus the border.
    let card_w = (text_w + 6).min(area.width);
    let card_h = (lines.len() as u16 + 2).min(area.height);
    // A stage too small for the card still gets the first line, centred and
    // unboxed. The rails can be dragged down to a few rows and the notice
    // disappearing there would take the only explanation with it.
    if card_w < 8 || card_h < 3 {
        let (text, _) = &lines[0];
        let x = area.x + area.width.saturating_sub(text.chars().count() as u16) / 2;
        let y = area.y + area.height / 2;
        put_str(buf, x, y, text, area.x + area.width, Pen::new(theme.attention, theme.ground));
        return;
    }
    let x0 = area.x + (area.width - card_w) / 2;
    let y0 = area.y + (area.height - card_h) / 2;
    let card = LRect::new(x0, y0, card_w, card_h);
    // The interior is repainted so the card is opaque: the point of a card over
    // a dimmed screen is that the words on it are not competing with whatever
    // the program had drawn underneath.
    for y in y0..y0 + card_h {
        for x in x0..x0 + card_w {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_char(' ');
                cell.set_bg(theme.surface);
                cell.set_style(Style::default());
            }
        }
    }
    draw_box(buf, card, "", theme.attention, theme.surface);
    let bound = x0 + card_w - 1;
    for (i, (text, strong)) in lines.iter().enumerate() {
        let y = y0 + 1 + i as u16;
        if y >= y0 + card_h - 1 {
            break;
        }
        let fg = if *strong { theme.attention } else { theme.muted };
        let mut pen = Pen::new(fg, theme.surface);
        pen.bold = *strong;
        // Centred within the card, so a long host name and a short one both
        // sit under the same middle.
        let x = x0 + 1 + (card_w - 2).saturating_sub(text.chars().count() as u16) / 2;
        put_str(buf, x, y, text, bound, pen);
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// One rail row: an optional marker, an optional pinned token, a
/// marquee-scrolled name, a right-aligned status token. Returns whether the name
/// is scrolling, so the caller knows to keep repainting.
///
/// `pin` is a short token that sits between the marker and the name and stays
/// put while the name travels — a git status code, and nothing longer. It is the
/// row's *kind*, so scrolling it out of view says nothing and loses the one
/// thing that was readable at a glance; only the name is too long to fit, so
/// only the name is what moves. Pass `""` for a row that has no such token.
#[allow(clippy::too_many_arguments)]
fn draw_row(
    buf: &mut Buffer,
    area: LRect,
    y: u16,
    cursor: bool,
    active: bool,
    pin: &str,
    left: &str,
    left_color: Color,
    right: &str,
    right_color: Color,
    tick: u64,
    theme: &Theme,
) -> bool {
    let marker = if active { "> " } else { "  " };
    let bg = theme.row_bg(cursor);
    let right_w = right.width() as u16;
    // The pin's columns, its separating space included — zero when there is no
    // pin, so a row without one starts its name exactly where it always did.
    let pin_w = if pin.is_empty() { 0 } else { pin.width() as u16 + 1 };
    let name_max = area.width.saturating_sub(2 + pin_w + right_w + 1);
    let (text, scrolling) = marquee(left, name_max as usize, tick);
    let right_edge = area.x + area.width;
    for x in area.x..right_edge {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(" ");
            cell.set_bg(bg);
        }
    }
    let marker_color = if active { theme.accent } else { theme.ink };
    put_str(buf, area.x, y, marker, right_edge, Pen::new(marker_color, bg));
    // Stop the name short of the status token: `marquee` budgets in chars while
    // `put_str` advances a column per char, so a name carrying a wide glyph
    // would otherwise paint over the status.
    let name_bound = right_edge.saturating_sub(right_w);
    put_str(buf, area.x + 2, y, pin, name_bound, Pen::new(left_color, bg));
    put_str(buf, area.x + 2 + pin_w, y, &text, name_bound, Pen::new(left_color, bg));
    if right_w < area.width {
        let rx = right_edge.saturating_sub(right_w);
        put_str(buf, rx, y, right, right_edge, Pen::new(right_color, bg));
    }
    scrolling
}

/// Now, as unix epoch millis — the clock the timers run on.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Seconds since an epoch-millis instant, saturating.
fn secs_since(ms: u64) -> u64 {
    now_ms().saturating_sub(ms) / 1000
}

/// The PROCESSES status token.
fn proc_status(p: &ProcessDto, theme: &Theme) -> (String, Color) {
    match p.exited {
        Some(0) => ("done".into(), theme.ink),
        Some(code) => (format!("FAIL({code})"), theme.danger),
        None => match p.status.as_str() {
            "ok" => ("ok".into(), theme.ok),
            "..." => ("...".into(), theme.attention),
            other => (other.to_string(), theme.ink),
        },
    }
}

/// The CHANGES box label: `" CHANGES (3) · main ↑2↓1 "`, or
/// `" CHANGES (3) · main · REBASING "` while a sequence is running.
///
/// The rail is the narrowest thing on screen and the only always-visible git
/// surface, so its title carries the three facts that change what you would do
/// next: which branch you are on, how far you have diverged, and whether git is
/// halfway through something. The sequence displaces the divergence when both
/// apply — you cannot push mid-rebase.
///
/// The footer names the branch too, but it names the *workspace's* — one line
/// for the whole screen, cut down first on a narrow terminal and gone entirely
/// in layout mode. Beside the file list is where "which branch am I about to
/// commit this to" is actually asked, and it is where the web client has always
/// put it.
///
/// Width-aware, because the branch is the one part of the title with no bound.
/// [`draw_box`] ellipsizes from the right, so a long branch name would take the
/// arrows with it — and the arrows are the half that says what to do next. The
/// branch is cut to whatever the rest leaves instead, and dropped outright
/// rather than shown as a stub on a rail too narrow to name it.
fn changes_label(c: &ChangesDto, width: u16) -> String {
    /// Fewer visible characters than this and the name is not a name any more.
    const MIN_BRANCH: usize = 6;
    let n = c.staged.len() + c.unstaged.len() + c.conflicted.len();
    let head = format!(" CHANGES ({n})");
    let tail = if c.state.in_progress() {
        format!(" · {} ", c.state.label())
    } else {
        let mut arrows = String::new();
        if c.ahead > 0 {
            arrows.push_str(&format!("↑{}", c.ahead));
        }
        if c.behind > 0 {
            arrows.push_str(&format!("↓{}", c.behind));
        }
        if arrows.is_empty() {
            " ".to_string()
        } else {
            format!(" {arrows} ")
        }
    };
    // The same budget `draw_box` will hold the label to, minus the parts of it
    // that are never the ones dropped. Three for the ` · ` in front of it.
    let room = (width.saturating_sub(4) as usize)
        .saturating_sub(head.chars().count() + tail.chars().count() + 3);
    match c.branch.chars().count() {
        _ if room < MIN_BRANCH => format!("{head}{tail}"),
        len if len <= room => format!("{head} · {}{tail}", c.branch),
        _ => format!("{head} · {}{tail}", ellipsize(&c.branch, room)),
    }
}

// ---------------------------------------------------------------------------
// The workbench
// ---------------------------------------------------------------------------

/// What one paint produced, beyond the cells themselves.
#[derive(Debug, Default, Clone, Copy)]
pub struct Painted {
    /// A row is marquee-scrolling, so the slow clock should keep repainting.
    pub wants_anim: bool,
    /// Loading dots are moving, so their clock should repaint. Gated, so an idle
    /// panel costs nothing.
    pub wants_fast_anim: bool,
}

/// Draw the whole workbench except the stage, which is blitted separately.
pub fn draw(
    buf: &mut Buffer,
    cols: u16,
    rows: u16,
    scene: &Scene<'_>,
    view: &View,
    theme: &Theme,
) -> Painted {
    let mut out = Painted::default();
    for cell in buf.content.iter_mut() {
        cell.set_bg(theme.ground);
    }
    if cols < 10 || rows < 5 {
        return out;
    }
    let geom = page_geom(cols, rows, view);
    let ws = scene.workspace;

    draw_tabbar(buf, &geom, scene.tabs, scene.daemons, view, theme);
    // A page that owns the whole band is drawn over the columns the rails
    // reserved, so they must not also be painted there — see `page_geom`.
    let rails = !view.page.owns_full_width();
    if rails && geom.left_box.width > 0 {
        if view.zen {
            draw_left_zen(buf, &geom, ws, theme);
        } else {
            out.wants_anim |= draw_left_rail(buf, &geom, ws, scene.system, view, theme);
        }
    }
    match view.page {
        Page::Booth => {
            let page = draw_booth_page(buf, cols, &geom, scene, view, theme);
            out.wants_anim |= page.wants_anim;
            out.wants_fast_anim |= page.wants_fast_anim;
        }
        Page::Agents => draw_stage_box(buf, &geom, ws, view, theme),
        Page::Files => draw_files_page(buf, &geom, Page::Files, scene.files, view, theme),
        Page::Docs => draw_files_page(buf, &geom, Page::Docs, scene.docs, view, theme),
        Page::Diff => draw_diff_page(buf, &geom, scene.diff, theme),
        Page::Docker => draw_docker_page(buf, &geom, scene.system, ws, scene.docker, view, theme),
        Page::Git => draw_git_page(buf, &geom, ws, scene.git, view, theme),
        Page::Settings => settings::draw(buf, &geom, scene.settings, view, theme),
        Page::Help => help::draw(buf, &geom, scene.help, view, theme),
        // The one page whose text is a reading of the wall clock rather than of
        // the daemon's state: `resets in 3h 12m` and `8s ago` both go stale on
        // their own, with nothing arriving to say so. Which is exactly what
        // `wants_anim` is for, and it is asked for only while the page is up —
        // the difference between a countdown that counts and a client that
        // never sleeps.
        Page::Usage => {
            usage::draw(buf, &geom, scene.usage, theme);
            out.wants_anim |= true;
        }
    }
    if rails && geom.right_box.width > 0 {
        if view.zen {
            draw_right_zen(buf, &geom, ws, theme);
        } else {
            out.wants_anim |= draw_right_rail(buf, &geom, ws, view, theme);
        }
    }
    // The host the active chip carries, so the footer can say which machine
    // its path is on. `None` on a single-daemon client, by the same rule the
    // chip itself uses — see [`Tab::host`].
    let host = scene.tabs.get(view.tab).and_then(|t| t.host);
    draw_footer(buf, &geom.footer, ws, host, view, theme);
    out
}

/// Draw the modal layer, if any.
///
/// Separate from [`draw`] because of z-order: the streamed pane is blitted onto
/// the stage *after* the chrome, so anything drawn during `draw` would be
/// painted over by it. An overlay is on top of everything by definition, so it
/// goes on last — chrome, then pane, then this.
pub fn draw_overlay_layer(buf: &mut Buffer, cols: u16, rows: u16, view: &View, theme: &Theme) {
    draw_booth_keys(buf, cols, rows, view, theme);
    draw_keys_card(buf, cols, rows, view, theme);
    match &view.overlay {
        Some(Overlay::Dialog(d)) => dialog::draw(buf, cols, rows, d, theme),
        Some(overlay) => draw_overlay(buf, cols, rows, overlay, theme),
        None => {}
    }
}

/// The rows a modal is showing, and where its box sits.
///
/// Split out of [`draw_overlay`] so a click can be resolved against exactly the
/// rows that were painted. A modal that is hit-tested against a second guess at
/// its own layout is the defect this exists to make impossible — and it is why
/// the daemon needed seven `list_overlay_hit` calls, one per modal, each with
/// its own hard-coded width.
///
/// A context menu opened by the pointer is the one modal that is not centred:
/// it carries the cell it was opened on, and [`menu_origin`] places it there.
fn overlay_layout(cols: u16, rows: u16, overlay: &Overlay) -> OverlayRows {
    let mut o = overlay_rows(overlay);
    if let Overlay::List(ListOverlay { meters: Some(meters), .. }) = overlay {
        if meters_fit(cols, rows) && meters.len() == o.lines.len() {
            let name_w = o.lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
            for (line, &n) in o.lines.iter_mut().zip(meters) {
                let n = n.min(METER_CELLS) as usize;
                let pad = name_w - line.chars().count() + 2;
                line.push_str(&" ".repeat(pad));
                line.push_str(&"█".repeat(n));
                line.push_str(&"░".repeat(METER_CELLS as usize - n));
            }
            o.meter_col = Some(name_w + 2);
        }
    }
    // Wide enough for the title as well as the content: a chooser whose items
    // are short ("sh", "amp") but whose question is long would otherwise cut the
    // question, which is the half that says what the list is for.
    let widest = o.lines.iter().map(|l| l.chars().count()).max().unwrap_or(20);
    let mut want_w = widest.max(o.title.chars().count()) as u16 + 4;
    if matches!(overlay, Overlay::List(list) if list.kind == ListKind::Space) {
        want_w = want_w.max(36);
    }
    // Held wide, so the box does not breathe with every letter typed into it.
    if matches!(overlay, Overlay::Worktrees(_)) {
        want_w = want_w.max(56);
    }
    let w = want_w.min(cols.saturating_sub(4)).max(12);
    let h = (o.lines.len() as u16 + 2).min(rows.saturating_sub(4)).max(3);
    let anchor = match overlay {
        Overlay::List(l) if matches!(l.kind, ListKind::Menu(_) | ListKind::Tags(_)) => l.anchor,
        _ => None,
    };
    let (x, y) = match anchor {
        Some(at) => menu_origin(cols, rows, w, h, at),
        None => (cols.saturating_sub(w) / 2, rows.saturating_sub(h) / 2),
    };
    o.rect = LRect::new(x, y, w, h);
    // Scrolled by the rule every other list uses, so the line under the cursor
    // is always drawn. A box shorter than its list used to show the first rows
    // and nothing else, and a cursor that walked off the end walked out of
    // sight.
    o.first = o.sel.map_or(0, |sel| first_visible(sel, h.saturating_sub(2)));
    o
}

/// Where a `w`×`h` context menu opened at `(ax, ay)` puts its top-left corner.
///
/// Below and right of the pointer, the way a desktop menu opens, so the cell
/// you clicked stays visible. On whichever axis that would run off the screen
/// it flips to the other side of the pointer, and a box taller or wider than
/// the room on both sides is held against the top or left edge.
fn menu_origin(cols: u16, rows: u16, w: u16, h: u16, (ax, ay): (u16, u16)) -> (u16, u16) {
    let x = if ax + 1 + w <= cols { ax + 1 } else { ax.saturating_sub(w) };
    let y = if ay + 1 + h <= rows { ay + 1 } else { ay.saturating_sub(h) };
    (x.min(cols.saturating_sub(w)), y.min(rows.saturating_sub(h)))
}

/// Cells in the bar beside an agent in the picker.
pub const METER_CELLS: u8 = 6;
/// The smallest terminal the picker's bars are drawn on. Under either number
/// the list is the names alone: the order still says what you start most, and a
/// bar squeezed into a few cells says nothing.
const METER_MIN_COLS: u16 = 60;
const METER_MIN_ROWS: u16 = 16;

/// Whether a terminal of this size has room for the picker's bars.
pub fn meters_fit(cols: u16, rows: u16) -> bool {
    cols >= METER_MIN_COLS && rows >= METER_MIN_ROWS
}

/// One modal, resolved into the rows it draws and the box they go in.
struct OverlayRows {
    title: String,
    lines: Vec<String>,
    /// The highlighted line, as an index into `lines`.
    sel: Option<usize>,
    /// Line and column of the text caret, for the two modals being typed into.
    caret: Option<(usize, usize)>,
    rect: LRect,
    /// The first line drawn, when the box is shorter than the list.
    first: usize,
    /// The column a bar starts at in every line, when the modal draws one.
    meter_col: Option<usize>,
}

/// Which line of the open modal is at `(x, y)`, if any.
///
/// Indexes the *lines* the modal drew, which is what the row-to-action mapping
/// in the loop already speaks: `Overlay::List` rows are its items, `Confirm`'s
/// are `no` and `yes` at 2 and 3, and `Search`'s hits start at 2 under the
/// query. `None` means the click missed, which every modal reads as "dismiss".
pub fn overlay_hit(cols: u16, rows: u16, overlay: &Overlay, x: u16, y: u16) -> Option<usize> {
    let o = overlay_layout(cols, rows, overlay);
    let r = o.rect;
    if x <= r.x || x + 1 >= r.right() || y <= r.y || y + 1 >= r.bottom() {
        return None;
    }
    let i = (y - r.y - 1) as usize;
    // Only as far as the box could actually show, which is what the drawing
    // clamps to — a click below the last visible line hits nothing.
    (i < o.lines.len().min(r.height.saturating_sub(2) as usize)).then_some(i + o.first)
}

/// The title, lines, cursor row and caret of a modal — everything about it that
/// is not geometry.
fn overlay_rows(overlay: &Overlay) -> OverlayRows {
    let (title, lines, sel, caret) = match overlay {
        Overlay::List(list) => {
            (format!(" {} ", list.title), list.items.clone(), Some(list.sel), None)
        }
        Overlay::Prompt(p) => {
            let mut lines = vec![p.text.clone()];
            if let Some(sub) = &p.subtitle {
                lines.push(String::new());
                lines.push(sub.clone());
            }
            (format!(" {} ", p.title), lines, None, Some((0usize, p.cursor)))
        }
        Overlay::Search(f) => {
            let mut lines = vec![format!("/{}", f.query)];
            lines.push(String::new());
            if f.hits.is_empty() {
                lines.push(if f.searching {
                    "searching…".into()
                } else {
                    "(nothing found)".into()
                });
            } else {
                lines.extend(f.hits.iter().map(SearchOverlay::label));
            }
            // `+2` skips the query row and the blank one under it.
            let sel = (!f.hits.is_empty()).then_some(f.sel + 2);
            // The caret sits after the `/`, so its column is one past the
            // character index.
            (" FIND ".to_string(), lines, sel, Some((0usize, f.cursor + 1)))
        }
        Overlay::Worktrees(w) => {
            let (lines, sel) = w.lines();
            (format!(" WORKTREE in {} ", w.project), lines, sel, Some((0usize, w.cursor + 6)))
        }
        // Drawn and hit-tested by `dialog`, which has its own layout; this arm
        // exists so the match stays exhaustive.
        Overlay::Dialog(d) => (format!(" {} ", d.title), d.lead.clone(), None, None),
        Overlay::Confirm(c) => {
            // "no" first, and selected first, so the keystroke that throws work
            // away is never the one that opened the box.
            let lines = vec![c.header.clone(), String::new(), "no".into(), "yes".into()];
            (format!(" {} ", c.title), lines, Some(2 + usize::from(c.yes)), None)
        }
    };
    OverlayRows {
        title,
        lines,
        sel,
        caret,
        rect: LRect::new(0, 0, 0, 0),
        first: 0,
        meter_col: None,
    }
}

/// A modal box, sized to its content and clamped to the screen: centred, or
/// at the pointer for a context menu (see [`menu_origin`]).
fn draw_overlay(buf: &mut Buffer, cols: u16, rows: u16, overlay: &Overlay, theme: &Theme) {
    // Everything is drawn as "a title, some lines, maybe a highlighted one,
    // maybe a caret". Five modals with one renderer rather than five, because
    // the box, the clearing and the clamping are the fiddly part and there is
    // no reason for them to exist five times. The rows and the box both come
    // from `overlay_layout`, which `overlay_hit` also reads, so a click lands
    // on the line it looks like it lands on.
    let OverlayRows { title, lines, sel, caret, rect, first, meter_col } =
        overlay_layout(cols, rows, overlay);
    let (x, y, w, h) = (rect.x, rect.y, rect.width, rect.height);

    // Clear behind it: a modal that lets the rails show through is unreadable
    // over a busy stage.
    for row in y..y + h {
        for col in x..x + w {
            if let Some(cell) = buf.cell_mut((col, row)) {
                cell.set_symbol(" ");
                cell.set_bg(theme.surface);
                cell.set_fg(theme.ink);
            }
        }
    }
    draw_box(buf, rect, &title, theme.rule_focus, theme.surface);

    let inner_w = w.saturating_sub(2);
    let bound = x + w - 1;
    let visible = h.saturating_sub(2) as usize;
    let tag_rows = match overlay {
        Overlay::List(ListOverlay { kind: ListKind::Tags(menu), .. }) => Some(menu.rows()),
        _ => None,
    };
    for (i, line) in lines.iter().enumerate().skip(first).take(visible) {
        let ly = y + 1 + (i - first) as u16;
        let cursor = sel == Some(i);
        let bg = if cursor { theme.selection } else { theme.surface };
        if cursor {
            for col in x + 1..bound {
                if let Some(cell) = buf.cell_mut((col, ly)) {
                    cell.set_bg(bg);
                }
            }
        }
        let room = inner_w.saturating_sub(2) as usize;
        match meter_col {
            // A bar is only coloured when the whole line fits: an ellipsized
            // line has lost the end the bar is at.
            Some(col) if line.chars().count() <= room => {
                let name: String = line.chars().take(col).collect();
                put_str(buf, x + 2, ly, &name, bound, Pen::new(theme.ink, bg));
                for (mx, ch) in (x + 2 + col as u16..).zip(line.chars().skip(col)) {
                    let fg = if ch == '█' { theme.accent } else { theme.faint };
                    put_str(buf, mx, ly, &ch.to_string(), bound, Pen::new(fg, bg));
                }
            }
            _ => {
                let text = ellipsize(line, room);
                put_str(buf, x + 2, ly, &text, bound, Pen::new(theme.ink, bg));
            }
        }
        // The tag menu's rows in the colours the fleet will draw them in, so
        // the menu is also the legend. `● role  lead` and `✓ label #bug` both
        // put the word at column 8 and the mark at column 0.
        if let Some(tag_rows) = &tag_rows {
            let ink = match tag_rows.get(i) {
                Some(TagRow::Role(r)) => Some((role_color(r, theme), true)),
                Some(TagRow::Label(l)) => Some((label_color(l, theme), false)),
                _ => None,
            };
            if let Some((fg, bold)) = ink {
                let n = line.chars().count() as u16;
                for col in (0..1).chain(8..n) {
                    let cx = x + 2 + col;
                    if cx < bound {
                        if let Some(cell) = buf.cell_mut((cx, ly)) {
                            cell.set_fg(fg);
                            if bold {
                                cell.modifier.insert(Modifier::BOLD);
                            }
                        }
                    }
                }
            }
        }
        // The caret is a reversed cell rather than the terminal's own: the real
        // cursor is parked on the streamed pane, and moving it here would drag
        // it back the moment the modal closed.
        if let Some((line, col)) = caret {
            if line == i {
                let cx = x + 2 + col as u16;
                if cx < bound {
                    if let Some(cell) = buf.cell_mut((cx, ly)) {
                        cell.set_bg(theme.ink);
                        cell.set_fg(theme.surface);
                    }
                }
            }
        }
    }
    // Lines above and below the window, in the one column the text leaves free.
    if visible > 0 && w > 4 {
        let mark = bound - 1;
        if first > 0 {
            put_str(buf, mark, y + 1, "▲", bound, Pen::new(theme.faint, theme.surface));
        }
        if first + visible < lines.len() {
            put_str(buf, mark, y + h - 2, "▼", bound, Pen::new(theme.faint, theme.surface));
        }
    }
}

/// Collapsed left rail: one two-cell marker per agent, then per process.
///
/// No spinner — the zen strip is a glance, not a display, and driving the
/// animation clock from a four-column strip would repaint the screen for
/// something nobody is reading.
fn draw_left_zen(buf: &mut Buffer, geom: &Geom, ws: Option<&WorkspaceDetail>, theme: &Theme) {
    draw_box(buf, geom.left_box, "", theme.rule, theme.ground);
    let x = geom.left_box.x + 1;
    let bottom = geom.left_box.y + geom.left_box.height.saturating_sub(1);
    let mut y = geom.left_box.y + 1;
    let Some(w) = ws else { return };

    for a in &w.agents {
        if y >= bottom {
            return;
        }
        let (glyph, role) = match (a.exited, a.state) {
            (Some(_), _) | (_, AgentState::Exited) => ("Ax", Role::Faint),
            (_, AgentState::Waiting) => ("A!", Role::Danger),
            (_, AgentState::Working) => ("A~", Role::Attention),
            (_, AgentState::Finished) => ("A*", Role::Info),
            (_, AgentState::Idle) => ("A ", Role::Ink),
        };
        put_str(buf, x, y, glyph, x + 2, Pen::new(theme.role(role), theme.ground));
        y += 1;
    }
    for p in &w.processes {
        if y >= bottom {
            return;
        }
        let (status, color) = proc_status(p, theme);
        let glyph = match status.as_str() {
            s if s.starts_with("FAIL") => "P✗",
            "ok" | "done" => "P✓",
            _ => "P·",
        };
        put_str(buf, x, y, glyph, x + 2, Pen::new(color, theme.ground));
        y += 1;
    }
}

/// Collapsed right rail: the change count, and nothing else.
fn draw_right_zen(buf: &mut Buffer, geom: &Geom, ws: Option<&WorkspaceDetail>, theme: &Theme) {
    draw_box(buf, geom.right_box, "", theme.rule, theme.ground);
    let Some(c) = ws.and_then(|w| w.changes.as_ref()) else { return };
    let n = c.staged.len() + c.unstaged.len() + c.conflicted.len();
    let (x, y) = (geom.right_box.x + 1, geom.right_box.y + 1);
    put_str(buf, x, y, &format!("C{n}"), x + 3, Pen::new(theme.attention, theme.ground));
}

// ---- BOOTH -----------------------------------------------------------------

/// Narrower than [`tree_width`]: BOOTH's middle column is a live pane, and a
/// terminal squeezed under ~60 columns is worse than a short list.
const BOOTH_FLEET_MIN_W: u16 = 22;
const BOOTH_COMPUTE_MIN_W: u16 = 20;

/// The band BOOTH draws into: the whole row between the tab bar and the footer.
///
/// **The one page that takes the rails' columns**, and the exception is
/// principled rather than convenient. Every other page is about one workspace,
/// so AGENTS and CHANGES beside it are about the same thing it is. BOOTH is about
/// the fleet — the left rail would list one workspace's agents beside a column
/// listing everyone's, and SYSTEM would draw the active machine's gauges beside
/// a column drawing every machine's. Keeping them would not be fixed chrome, it
/// would be the same two questions answered twice, differently, side by side.
///
/// The tab bar and the footer do not move, which is the part of the promise
/// that matters: you always know where you are and how to leave.
pub fn booth_area(_cols: u16, geom: &Geom) -> LRect {
    // Already the whole band once `page_geom` has widened it, which is the one
    // place that arithmetic lives.
    geom.stage_box
}

/// The geometry a page is *drawn into*: [`Chrome::compute`]'s rectangles, with
/// the stage widened to the whole band on the pages that own it.
///
/// [`Chrome`] itself stays page-agnostic on purpose — it is shared by both
/// renderers and must not depend on which page is up — so the widening happens
/// here, once, and everything downstream reads it without knowing. That matters
/// most for [`stage_rect`]: it is the measurement the daemon is told to size a
/// pane to, so a page that widened its body without widening that would be
/// streamed frames the wrong shape, which does not fail loudly, it just looks
/// subtly wrong.
pub fn page_geom(cols: u16, rows: u16, view: &View) -> Geom {
    let mut geom = Geom::compute(cols, rows, view.zen, view.geom, system_h_wanted(&view.gauges));
    if !view.page.owns_full_width() {
        return geom;
    }
    // The rails are not drawn on these pages, so their columns are free — and
    // now that the spaces are a tab-bar menu there is nothing else on the band
    // to reserve, so a full-width page really does start at column zero.
    let band = LRect::new(0, geom.stage_box.y, cols, geom.stage_box.height);
    geom.stage_box = band;
    geom.stage_inner = LRect::new(
        band.x + 1,
        band.y + 1,
        band.width.saturating_sub(2),
        band.height.saturating_sub(2),
    );
    geom
}

/// The BOOTH page's three columns, carved out of the band it is given.
pub struct BoothColumns {
    pub fleet_box: LRect,
    /// The fleet list: the whole inside of its box. The NEEDS YOU tray that
    /// sat above it drew every waiting agent a second time, so it is gone, and
    /// what it said is the row's own icon and the scrollbar's map now.
    pub fleet_rows: LRect,
    pub stage_box: LRect,
    pub stage_inner: LRect,
    pub compute_box: LRect,
    pub compute_rows: LRect,
}

/// Split the stage box into fleet | stage | compute.
///
/// Shares of the width rather than constants, for the same reason
/// [`tree_width`] is: a wide terminal should give the pane the room, a narrow
/// one should still list names. Below the point where all three would be
/// unusable the side columns collapse to zero and BOOTH degrades to the pane
/// alone, which is what every other page does when the rails will not fit.
pub fn booth_columns(stage_box: LRect) -> BoothColumns {
    booth_columns_with(stage_box, BoothWidths::default())
}

/// [`booth_columns`] with the widths the pointer has set, off the page's own
/// geometry. Every caller that has a [`View`] goes through here, so the drawing,
/// the hit-testing and the size the pane is told to be cannot disagree.
pub fn booth_columns_of(cols: u16, geom: &Geom, view: &View) -> BoothColumns {
    booth_columns_with(booth_area(cols, geom), view.booth_w)
}

/// Column widths the pointer has chosen for BOOTH, where it has: `None` is the
/// width BOOTH works out for itself from the terminal's.
///
/// Remembered in `[ui]` as `booth_fleet` and `booth_compute`, beside the rails
/// — see [`PageWidths`]. It was held on the [`View`] only, on the argument that
/// a width picked on one terminal is not a good guess for the next one; the
/// rails had already answered that by being fitted again at draw time, and
/// [`booth_columns_with`] fits these the same way, so a remembered width on a
/// smaller terminal is a narrower column rather than a broken page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoothWidths {
    pub fleet: Option<u16>,
    pub compute: Option<u16>,
}

/// The list widths the pointer sets on the full-width pages: BOOTH's two side
/// columns and the DOCKER and GIT list columns. The rails' geometry is
/// [`RailGeom`]; this is the rest of what a border drag can change.
///
/// `None` is the width the page works out for itself, as it is on the
/// [`View`], and the file says so by not having the key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageWidths {
    pub booth: BoothWidths,
    pub docker: Option<u16>,
    pub git: Option<u16>,
}

/// The ceiling a remembered page width is held to when it is read. The floor
/// is each column's own; the real ceiling is the terminal's, and that is
/// applied again on every frame, so this exists only so a hand-typed
/// `booth_fleet = 9000` reads as a wide column rather than as a number nothing
/// downstream was written to expect.
pub const PAGE_LIST_MAX_W: u16 = 200;

impl PageWidths {
    /// What the [`View`] has now.
    pub fn of(view: &View) -> Self {
        PageWidths { booth: view.booth_w, docker: view.docker_w, git: view.git_w }
    }

    /// Put these on the [`View`].
    pub fn apply(self, view: &mut View) {
        view.booth_w = self.booth;
        view.docker_w = self.docker;
        view.git_w = self.git;
    }
}

/// The page widths a `[ui]` section asks for, clamped the way
/// [`geom_from_config`] clamps the rails: to each column's own floor and to
/// [`PAGE_LIST_MAX_W`], rather than ignored when out of range.
pub fn page_widths_from_config(ui: &crate::config::UiConfig) -> PageWidths {
    let fit = |w: Option<u16>, floor: u16| w.map(|w| w.clamp(floor, PAGE_LIST_MAX_W));
    PageWidths {
        booth: BoothWidths {
            fleet: fit(ui.booth_fleet, BOOTH_FLEET_MIN_W),
            compute: fit(ui.booth_compute, BOOTH_COMPUTE_MIN_W),
        },
        docker: fit(ui.docker_list, TREE_MIN_W),
        git: fit(ui.git_list, GIT_LIST_MIN_W),
    }
}

/// [`booth_columns`] given a say in the widths. A chosen width is held to the
/// same floors as the default and leaves the stage [`MIN_STAGE_W`].
pub fn booth_columns_with(stage_box: LRect, pref: BoothWidths) -> BoothColumns {
    let w = stage_box.width;
    let mut fleet_w = (w / 4).clamp(BOOTH_FLEET_MIN_W, 40);
    let mut compute_w = (w / 4).clamp(BOOTH_COMPUTE_MIN_W, 36);
    if let Some(f) = pref.fleet {
        let hi = w.saturating_sub(compute_w + MIN_STAGE_W).max(BOOTH_FLEET_MIN_W);
        fleet_w = f.clamp(BOOTH_FLEET_MIN_W, hi);
    }
    if let Some(c) = pref.compute {
        let hi = w.saturating_sub(fleet_w + MIN_STAGE_W).max(BOOTH_COMPUTE_MIN_W);
        compute_w = c.clamp(BOOTH_COMPUTE_MIN_W, hi);
    }
    if w < fleet_w + compute_w + MIN_STAGE_W {
        fleet_w = 0;
        compute_w = 0;
    }
    let stage_w = w.saturating_sub(fleet_w + compute_w);

    let fleet_box = LRect::new(stage_box.x, stage_box.y, fleet_w, stage_box.height);
    let stage_box_ = LRect::new(stage_box.x + fleet_w, stage_box.y, stage_w, stage_box.height);
    let compute_box =
        LRect::new(stage_box.x + fleet_w + stage_w, stage_box.y, compute_w, stage_box.height);

    let fleet_rows = LRect::new(
        fleet_box.x + 1,
        fleet_box.y + 1,
        fleet_w.saturating_sub(2),
        fleet_box.height.saturating_sub(2),
    );

    BoothColumns {
        fleet_box,
        fleet_rows,
        stage_inner: LRect::new(
            stage_box_.x + 1,
            stage_box_.y + 1,
            stage_box_.width.saturating_sub(2),
            stage_box_.height.saturating_sub(2),
        ),
        stage_box: stage_box_,
        compute_rows: LRect::new(
            compute_box.x + 1,
            compute_box.y + 1,
            compute_box.width.saturating_sub(2),
            compute_box.height.saturating_sub(2),
        ),
        compute_box,
    }
}

/// Where a machine sits in BOOTH: `local` first, then the rest by name.
///
/// By name rather than by daemon index, because the index is the order the
/// links came up in. Remembered machines are dialled in parallel at start and
/// each is appended when its ssh lands, so two of them swapped places on any
/// restart where the other one answered first.
fn machine_sort_key(label: &str) -> (bool, &str) {
    (label != "local", label)
}

/// The daemons in the order BOOTH lists them, as indices into `machines`.
///
/// One order for the fleet and the COMPUTE column, so the two never disagree
/// about which machine comes first. Stable, so two
/// machines with the same name keep their daemon order between them.
pub fn booth_machine_order(machines: &[MachineRow<'_>]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..machines.len()).collect();
    order.sort_by_key(|&d| machine_sort_key(machines[d].label));
    order
}

/// The fleet column's rows: machine, then space, then its agents.
///
/// The order is a pure function of *identity* — machine name (see
/// [`booth_machine_order`]), then tab order, then spawn order — and reads no
/// agent state at all. That is what makes it
/// safe to click: `all_agent_rows` is already in this order, so an agent's row
/// is where it was an hour ago and a state change redraws the glyph in place
/// rather than moving the row out from under the cursor.
///
/// The alternative was measured and rejected. A list re-sorted by urgency on
/// the daemon's ~2s sampler tick travels ~174 positions per ten ticks at 24
/// agents, and banding plus hysteresis only brought that to 169, because
/// damping changes *when* a row moves and not *how far*. Attention
/// is surfaced in place instead: by the row's icon, and by the scrollbar's map
/// of the whole list (see [`fleet_map`]) for the rows scrolled out of view.
///
/// **Driven by the machine and project lists, not by the agents.** Walking the
/// agents emitted a header only where one existed to sit above, so a machine
/// with nothing open and a project with nothing running were both invisible —
/// on the page whose whole job is showing you every machine and every project.
/// Folding cannot reorder anything either, because a folded row is simply not
/// emitted and the ones around it keep the positions they had.
pub fn booth_rows<'a>(
    spaces: &'a [SpaceRow<'a>],
    machines: &'a [MachineRow<'a>],
    folds: &Folds,
    arrange: &Arrange,
) -> Vec<BoothRow<'a>> {
    let mut out = Vec::new();
    for daemon in booth_machine_order(machines) {
        let m = &machines[daemon];
        let mut mine: Vec<&SpaceRow<'a>> = spaces.iter().filter(|s| s.daemon == daemon).collect();
        arrange.sort_spaces(m.label, &mut mine);
        let agents = mine.iter().map(|s| s.agents.len()).sum();
        let folded = folds.machine_folded(m.label);
        out.push(BoothRow::Machine { label: m.label, agents, daemon, folded });
        if folded {
            continue;
        }
        for group in projects_of(mine) {
            let tree = group.len() > 1;
            if let (true, Some(c)) = (tree, group[0].checkout) {
                let folded = folds.project_folded(m.label, &c.key);
                out.push(BoothRow::Project {
                    space: *group[0],
                    machine: m.label,
                    trees: group.len(),
                    folded,
                    news: group
                        .iter()
                        .flat_map(|s| s.agents.iter())
                        .map(|a| agent_news(a.agent))
                        .max()
                        .unwrap_or(FleetNews::Nothing),
                    preview: loudest(&group),
                });
                if folded {
                    continue;
                }
            }
            for space in &group {
                push_space(&mut out, space, m.label, tree, folds, arrange);
            }
            let count = group[0].checkout.map_or(0, |c| c.closed.len());
            let shut = !tree && folds.space_folded(m.label, group[0].cwd);
            if count > 0 && !shut {
                out.push(BoothRow::Closed { space: *group[0], machine: m.label, count, tree });
            }
        }
    }
    out
}

/// `spaces` gathered into projects: the checkouts of one repository together,
/// where the first of them was, with the main one ahead of the rest.
fn projects_of<'b, 'a>(spaces: Vec<&'b SpaceRow<'a>>) -> Vec<Vec<&'b SpaceRow<'a>>> {
    let mut out: Vec<Vec<&'b SpaceRow<'a>>> = Vec::new();
    for s in spaces {
        let key = s.checkout.map(|c| &c.key);
        match out.iter_mut().find(|g| key.is_some() && g[0].checkout.map(|c| &c.key) == key) {
            Some(g) => g.push(s),
            None => out.push(vec![s]),
        }
    }
    for g in &mut out {
        g.sort_by_key(|s| !s.is_main());
    }
    out
}

/// The agent in these workspaces that most needs you, as an index into the
/// fleet list. Stable, for the reason [`booth_preview`] gives.
fn loudest(spaces: &[&SpaceRow<'_>]) -> Option<usize> {
    spaces
        .iter()
        .flat_map(|s| s.agents.iter().enumerate().map(|(i, a)| (s.first + i, a)))
        .min_by_key(|(_, a)| need_rank(a.agent).unwrap_or(u8::MAX))
        .map(|(i, _)| i)
}

/// One workspace's row and, unless it is folded, its agents'.
fn push_space<'a>(
    out: &mut Vec<BoothRow<'a>>,
    space: &SpaceRow<'a>,
    machine: &'a str,
    tree: bool,
    folds: &Folds,
    arrange: &Arrange,
) {
    let folded = folds.space_folded(machine, space.cwd);
    out.push(BoothRow::Space { space: *space, machine, folded, tree });
    if folded {
        return;
    }
    // `sel` stays the agent's place in the fleet list, whatever the order: it
    // is an identity, and only the row it is drawn on moves.
    let mut idx: Vec<usize> = (0..space.agents.len()).collect();
    arrange.sort_agents(machine, space, &mut idx);
    for (i, depth, trail, last) in nest_agents(space, &idx) {
        let sel = space.first + i;
        out.push(BoothRow::Agent { row: space.agents[i], sel, depth, trail, last, tree });
    }
}

/// A project's agents with each subagent right under the agent that spawned it,
/// to any depth: `(index, depth, trail, last)` per row, in drawing order.
///
/// `idx` is the order the person chose, and it still decides every sibling
/// group — only a child's *place* is taken from its parent. An agent whose
/// parent is not in this project (it was closed, or lives elsewhere) is a root,
/// so nothing is ever left out of the list.
fn nest_agents(space: &SpaceRow<'_>, idx: &[usize]) -> Vec<(usize, u16, u32, bool)> {
    nest(idx, |i| space.agents[i].agent.pane, |i| space.agents[i].agent.parent)
}

/// The tree walk behind [`nest_agents`] and [`rail_agents`], over any list:
/// `pane` names entry `i` and `parent` names the pane it hangs under.
///
/// `idx` is the sibling order, and it is kept; only a child's *place* comes
/// from its parent. An entry whose parent is not in `idx` is a root, so nothing
/// is ever left out.
fn nest(
    idx: &[usize],
    pane: impl Fn(usize) -> PaneId,
    parent: impl Fn(usize) -> Option<PaneId>,
) -> Vec<(usize, u16, u32, bool)> {
    let here = |p: PaneId| idx.iter().any(|&i| pane(i) == p);
    let parent_of = |i: usize| parent(i).filter(|p| here(*p));
    let mut out = Vec::with_capacity(idx.len());
    // Depth is capped by the 32 bits of `trail`; a chain deeper than that is
    // drawn flat from there on rather than refused.
    #[allow(clippy::too_many_arguments)]
    fn walk(
        idx: &[usize],
        under: Option<PaneId>,
        pane: &dyn Fn(usize) -> PaneId,
        parent_of: &dyn Fn(usize) -> Option<PaneId>,
        depth: u16,
        trail: u32,
        out: &mut Vec<(usize, u16, u32, bool)>,
    ) {
        let kids: Vec<usize> = idx
            .iter()
            .copied()
            .filter(|&i| parent_of(i) == under && !out.iter().any(|r| r.0 == i))
            .collect();
        for (n, &i) in kids.iter().enumerate() {
            let last = n + 1 == kids.len();
            out.push((i, depth, trail, last));
            if depth < 31 {
                let t = if last { trail | (1 << depth) } else { trail };
                walk(idx, Some(pane(i)), pane, parent_of, depth + 1, t, out);
            }
        }
    }
    walk(idx, None, &pane, &parent_of, 0, 0, &mut out);
    // A parent cycle has no root, so the walk never reaches it. The daemon
    // sets a parent once, at spawn, so it cannot make one; this is for a list
    // put together some other way, which must still show every entry.
    for &i in idx {
        if !out.iter().any(|r| r.0 == i) {
            out.push((i, 0, 0, true));
        }
    }
    out
}

/// One row of the AGENTS rail: an agent, in tree order, with what folding has
/// hidden under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RailAgent {
    /// Index into the workspace's `agents`.
    pub idx: usize,
    /// How many agents it is under; see [`agent_branch`] for `trail` and `last`.
    pub depth: u16,
    pub trail: u32,
    pub last: bool,
    /// How many agents hang under it, at any depth. Folding hides exactly these.
    pub family: usize,
    /// Its helpers are folded away.
    pub folded: bool,
    /// Index into `agents` of the agent whose status the row shows. It is the
    /// agent itself unless the row is folded and something under it needs you
    /// more: a waiting helper must not disappear into a folded parent.
    pub shows: usize,
}

/// The AGENTS rail's rows: each helper right under the agent that started it,
/// the workspace's own order among siblings, and nothing below a folded agent.
///
/// The cursor ([`View::agent_sel`]) counts these rows, not the workspace's
/// agents, so every caller that turns a row back into an agent goes through
/// here. That is the one way the drawing, the hit test and the keys can agree.
pub fn rail_agents(
    agents: &[AgentDto],
    ws: SessionId,
    folds: &BTreeSet<(SessionId, PaneId)>,
) -> Vec<RailAgent> {
    let idx: Vec<usize> = (0..agents.len()).collect();
    let tree = nest(&idx, |i| agents[i].pane, |i| agents[i].parent);
    let mut out = Vec::with_capacity(tree.len());
    let mut hide_below: Option<u16> = None;
    for (n, &(i, depth, trail, last)) in tree.iter().enumerate() {
        if let Some(d) = hide_below {
            if depth > d {
                continue;
            }
            hide_below = None;
        }
        let under = tree[n + 1..].iter().take_while(|r| r.1 > depth);
        let family = under.clone().count();
        let folded = family > 0 && folds.contains(&(ws, agents[i].pane));
        let shows = if folded {
            // The earliest of the most urgent, so the parent wins its own ties.
            let mut best = i;
            for r in under {
                if urgency(&agents[r.0]) > urgency(&agents[best]) {
                    best = r.0;
                }
            }
            best
        } else {
            i
        };
        if folded {
            hide_below = Some(depth);
        }
        out.push(RailAgent { idx: i, depth, trail, last, family, folded, shows });
    }
    out
}

/// A worktree of the project on screen, as the AGENTS rail lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailTree {
    pub id: SessionId,
    pub name: String,
    /// [`tree_note`]'s: files changed, commits not pushed.
    pub note: String,
    pub agents: usize,
    pub asks: bool,
    pub unread: bool,
}

/// A row of the AGENTS rail. The cursor counts these.
#[derive(Debug, Clone, Copy)]
pub enum RailRow {
    /// A worktree, as an index into [`View::rail_trees`].
    Tree(usize),
    Agent(RailAgent),
    /// Worktrees on disk that are not open.
    Closed,
}

impl RailRow {
    pub fn agent(&self) -> Option<&RailAgent> {
        match self {
            RailRow::Agent(a) => Some(a),
            _ => None,
        }
    }
}

/// The AGENTS rail. One checkout open is the plain list of its agents; with
/// more, the project's worktrees are listed as BOOTH lists them, and the one on
/// screen is open with its agents under it.
pub fn rail_list(agents: &[AgentDto], ws: SessionId, view: &View) -> Vec<RailRow> {
    let rows = rail_agents(agents, ws, &view.agent_folds).into_iter().map(RailRow::Agent);
    let here = view.rail_trees.iter().position(|t| t.id == ws);
    if here.is_none() && !view.rail_trees.is_empty() {
        return rows.collect();
    }
    let open = here.map_or(0, |i| i + 1);
    let mut out: Vec<RailRow> = (0..open).map(RailRow::Tree).collect();
    out.extend(rows);
    out.extend((open..view.rail_trees.len()).map(RailRow::Tree));
    if view.rail_closed > 0 {
        out.push(RailRow::Closed);
    }
    out
}

/// The project a workspace is a worktree of, as the rail lists it: its open
/// worktrees in the fleet's order, and how many more there are on disk. No list
/// while it is the only one open.
pub fn rail_trees(
    spaces: &[SpaceRow<'_>],
    machines: &[MachineRow<'_>],
    arrange: &Arrange,
    daemon: usize,
    ws: SessionId,
) -> (Vec<RailTree>, usize) {
    let rows = booth_rows(spaces, machines, &Folds::default(), arrange);
    let Some(me) = spaces.iter().find(|s| s.daemon == daemon && s.id == ws) else {
        return Default::default();
    };
    let kin = |s: &SpaceRow<'_>| s.daemon == daemon && repo_key(s) == repo_key(me);
    let mut trees = Vec::new();
    let mut closed = 0;
    for r in &rows {
        match r {
            BoothRow::Space { space, tree: true, .. } if kin(space) => trees.push(RailTree {
                id: space.id,
                name: space.tree_name(),
                note: tree_note(space),
                agents: space.agents.len(),
                asks: space.agents.iter().any(|a| a.agent.state == AgentState::Waiting),
                unread: space.agents.iter().any(|a| a.agent.unread),
            }),
            BoothRow::Closed { space, count, .. } if kin(space) => closed = *count,
            _ => {}
        }
    }
    (trees, closed)
}

/// How much an agent needs you, in NEEDS YOU's order: a question, then an
/// unread crash, then an unread finished turn, then one still working.
fn urgency(a: &AgentDto) -> u8 {
    let crashed = a.exited.is_some_and(|c| c != 0);
    match a.state {
        AgentState::Waiting => 4,
        _ if crashed && a.unread => 3,
        AgentState::Finished if a.unread => 2,
        AgentState::Working => 1,
        _ => 0,
    }
}

/// How deep the AGENTS rail indents before it stops: three levels is six
/// columns of a rail that is often 28 wide, and a name still has to fit beside
/// them. Deeper helpers draw at this depth with `…` in place of their branch.
pub const RAIL_DEPTH_MAX: u16 = 3;

/// The branch glyphs in front of a subagent's icon: `│ ` for each ancestor that
/// has more siblings below, blanks where it does not, then `├ ` or `└ `.
/// Empty for a top-level agent.
fn agent_branch(depth: u16, trail: u32, last: bool) -> String {
    if depth == 0 {
        return String::new();
    }
    let mut s = String::new();
    for level in 1..depth {
        s.push_str(if trail & (1 << level) != 0 { "  " } else { "│ " });
    }
    s.push_str(if last { "└ " } else { "├ " });
    s
}

/// The tab bar's chips in the fleet's order: each project's tab, in the order
/// the fleet lists the projects with nothing folded. Tabs the fleet does not
/// list keep their places at the end.
pub fn fleet_tab_order(
    spaces: &[SpaceRow<'_>],
    machines: &[MachineRow<'_>],
    arrange: &Arrange,
    tabs: usize,
) -> Vec<usize> {
    let mut out: Vec<usize> = booth_rows(spaces, machines, &Folds::default(), arrange)
        .iter()
        .filter_map(|r| match r {
            BoothRow::Space { space, .. } => Some(space.tab),
            _ => None,
        })
        .filter(|&t| t < tabs)
        .collect();
    for t in 0..tabs {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// One chip per project: `order` with each project's worktrees folded into the
/// chip where its first one was. Returns the chips, each as the tab a press on
/// it goes to, and for every tab the chip that stands for it.
///
/// `rank` says which worktree that is, lowest first.
pub fn project_chips<K: Ord>(
    order: &[usize],
    spaces: &[SpaceRow<'_>],
    rank: impl Fn(&SpaceRow<'_>) -> K,
) -> (Vec<usize>, Vec<usize>) {
    let space = |t: usize| spaces.iter().find(|s| s.tab == t);
    let project = |t: usize| space(t).and_then(|s| Some((s.daemon, &s.checkout?.key)));
    let mut chips = Vec::new();
    let mut of: Vec<usize> = (0..order.len()).collect();
    for (p, &t) in order.iter().enumerate() {
        let key = project(t);
        let kin = |&&o: &&usize| o == t || (key.is_some() && project(o) == key);
        if order[..p].iter().any(|o| kin(&o)) {
            continue;
        }
        let members: Vec<usize> = order.iter().filter(kin).copied().collect();
        let chip = members.iter().copied().min_by_key(|&m| space(m).map(&rank)).unwrap_or(t);
        for m in members {
            of[m] = chip;
        }
        chips.push(chip);
    }
    (chips, of)
}

/// The chip that stands for a tab: its own, or its project's.
pub fn chip_of(view: &View, tab: usize) -> usize {
    view.tab_chip.get(tab).copied().unwrap_or(tab)
}

/// The order the tab bar draws its chips in, as indices into the tab list.
///
/// [`View::tab_order`] when every tab has its chip in it, and the plain order
/// otherwise — so a frame drawn before the client has filled it in, or one
/// where a tab opened since, still draws every chip.
pub fn tab_order(view: &View, tabs: usize) -> Vec<usize> {
    let ok = (view.tab_chip.is_empty() || view.tab_chip.len() == tabs)
        && view.tab_order.iter().all(|&t| t < tabs)
        && (0..tabs).all(|t| view.tab_order.contains(&chip_of(view, t)));
    if ok {
        view.tab_order.clone()
    } else {
        (0..tabs).collect()
    }
}

/// The tab of the project the fleet row at `sel` belongs to: the project
/// itself, an agent's project, or a machine's first project.
pub fn booth_row_tab(rows: &[BoothRow<'_>], spaces: &[SpaceRow<'_>], sel: usize) -> Option<usize> {
    match rows.get(sel)? {
        BoothRow::Space { space, .. }
        | BoothRow::Project { space, .. }
        | BoothRow::Closed { space, .. } => Some(space.tab),
        BoothRow::Agent { row, .. } => spaces
            .iter()
            .find(|s| s.daemon == row.daemon && s.id == row.workspace_id)
            .map(|s| s.tab),
        BoothRow::Machine { .. } => rows[sel + 1..].iter().find_map(|r| match r {
            BoothRow::Space { space, .. } | BoothRow::Project { space, .. } => Some(space.tab),
            _ => None,
        }),
    }
}

/// The agent the cursor is on, as an index into the fleet list — `None` when it
/// is on a machine or a project.
///
/// The one reading of [`View::booth_sel`] that anything acting on an agent goes
/// through: `x`, the row menu and `enter` all ask this rather than keeping an
/// agent index of their own beside the cursor.
pub fn booth_selected(rows: &[BoothRow<'_>], sel: usize) -> Option<usize> {
    match rows.get(sel)? {
        BoothRow::Agent { sel, .. } => Some(*sel),
        _ => None,
    }
}

/// The agent the middle column shows, as an index into the fleet list.
///
/// On an agent row, that agent. **On a project row, the agent in it that most
/// needs you** — so walking the fleet is a fly-over of each project's screen
/// rather than a cursor that keeps pointing the pane at somewhere it has left.
/// A project with nothing running, and a machine row, preview nothing: there is
/// no honest answer and the stage says so.
///
/// Ranked by [`need_rank`] and stable: the pick decides which of a project's
/// screens you are shown, and one that re-broke its own ties every tick would
/// flick between two agents while you read.
pub fn booth_preview(rows: &[BoothRow<'_>], sel: usize) -> Option<usize> {
    match rows.get(sel)? {
        BoothRow::Agent { sel, .. } => Some(*sel),
        BoothRow::Space { space, .. } => loudest(&[space]),
        BoothRow::Project { preview, .. } => *preview,
        BoothRow::Machine { .. } | BoothRow::Closed { .. } => None,
    }
}

/// What a fleet row *is*, whatever row it is drawn on.
///
/// [`View::booth_sel`] is a row number, and the row a chat is drawn on is not
/// fixed: in `a-z` a chat that renames itself (claude's `/rename`, or simply a
/// new task title) sorts somewhere else, and a chat starting or closing above
/// it pushes it down or pulls it up. A cursor that stayed on the number would
/// put a different chat on the stage under you. This is what the cursor holds
/// on to instead — see [`FleetAnchor`].
///
/// A machine by its label, a project by its machine and id, and an agent by its
/// daemon and pane: a pane id is a counter inside one daemon, so the daemon is
/// half of the address (see `fleet_row_of`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetKey {
    Machine(String),
    Space(String, SessionId),
    /// By its repository's key.
    Project(String, String),
    Closed(String, String),
    Agent(usize, PaneId),
}

/// The key of the repository a workspace is a checkout of.
pub fn repo_key(space: &SpaceRow<'_>) -> String {
    space.checkout.map(|c| c.key.clone()).unwrap_or_default()
}

impl FleetKey {
    pub fn of(row: &BoothRow<'_>) -> Self {
        match row {
            BoothRow::Machine { label, .. } => Self::Machine((*label).to_string()),
            BoothRow::Space { space, machine, .. } => Self::Space((*machine).to_string(), space.id),
            BoothRow::Project { space, machine, .. } => {
                Self::Project((*machine).to_string(), repo_key(space))
            }
            BoothRow::Closed { space, machine, .. } => {
                Self::Closed((*machine).to_string(), repo_key(space))
            }
            BoothRow::Agent { row, .. } => Self::Agent(row.daemon, row.agent.pane),
        }
    }

    /// The row this is drawn on now, if it is drawn at all.
    pub fn row_in(&self, rows: &[BoothRow<'_>]) -> Option<usize> {
        rows.iter().position(|r| Self::of(r) == *self)
    }
}

/// What BOOTH's cursor was on when it was last looked at, and the row it was
/// drawn on then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetAnchor {
    key: FleetKey,
    row: usize,
}

impl FleetAnchor {
    /// Put the cursor back on the row it was on, wherever that row went, and
    /// re-anchor. True if the cursor moved.
    ///
    /// Renaming the chat you were typing into, in `a-z`, re-sorted it away
    /// from the cursor, and the stage — which follows the cursor — showed
    /// whichever chat had sorted into its place. Your next keys went there.
    ///
    /// **Only a cursor nobody moved is carried.** When `sel` is still the row
    /// it was at the last call, whatever changed the rows was the fleet, and
    /// the cursor follows its row. When it is not, a key, a click or a follow
    /// put it there on purpose, and that wins: the anchor is retaken from where
    /// it now is. A row no longer drawn at all — closed, or folded away —
    /// leaves the cursor on its number, as before.
    pub fn hold(anchor: &mut Option<Self>, rows: &[BoothRow<'_>], sel: &mut usize) -> bool {
        let before = *sel;
        if let Some(a) = anchor.as_ref().filter(|a| a.row == *sel) {
            if let Some(row) = a.key.row_in(rows) {
                *sel = row;
            }
        }
        *anchor = rows.get(*sel).map(|r| Self { key: FleetKey::of(r), row: *sel });
        *sel != before
    }
}

/// Every project on every machine, as fold keys — what `Z` needs to decide
/// whether it is folding or unfolding.
pub fn booth_space_keys(spaces: &[SpaceRow<'_>], machines: &[MachineRow<'_>]) -> Vec<String> {
    spaces
        .iter()
        .filter_map(|s| machines.get(s.daemon).map(|m| crate::views::key(Some(m.label), s.cwd)))
        .collect()
}

/// How loudly an agent is asking, lowest first. `None` means it is not asking
/// at all.
///
/// The gradations, and why they are in this order:
///
/// 1. **Blocked on you** — a question or a bell. Nothing behind it can move
///    until you answer, so it outranks anything that has already stopped.
/// 2. **Died unread** — a non-zero exit you have not seen. Worse news than a
///    completed turn, and unlike a question it will not ask twice.
/// 3. **Landed unread** — a finished turn, or a clean exit. Your move, in your
///    own time.
fn need_rank(a: &AgentDto) -> Option<u8> {
    match a.state {
        AgentState::Waiting => Some(0),
        _ if !a.unread => None,
        AgentState::Exited if a.exited.is_some_and(|c| c != 0) => Some(1),
        AgentState::Finished | AgentState::Exited => Some(2),
        // `unread` is only ever set on the two states above, so this is
        // unreachable in practice — and is a quiet `None` rather than a panic
        // because a future daemon is allowed to widen the field without this
        // client, built before it, falling over.
        _ => None,
    }
}

/// Tree connectors share the existing indentation cells, so action spans do
/// not move. Hidden children never leave dangling branches after folding.
fn fleet_spines(rows: &[BoothRow<'_>]) -> Vec<String> {
    let mut spines = vec![String::new(); rows.len()];
    // Whether another row at this level comes further down, before the branch
    // it is on ends. Read from the bottom, so it is known before it is drawn.
    let mut more = [false; 4];
    for (row, spine) in rows.iter().zip(&mut spines).rev() {
        let level = row.level();
        for (l, more) in more.iter().enumerate().take(level + 1).skip(1) {
            spine.push_str(match (l == level, more) {
                (true, true) => "├─",
                (true, false) => "└─",
                (false, true) => "│ ",
                (false, false) => "  ",
            });
        }
        more[level] = level > 0;
        more[level + 1..].fill(false);
    }
    spines
}

/// Machine-name bounds shared by painting and pointer resolution. The count
/// (or empty-state text) keeps its cells even when the name has to scroll, and
/// both stop short of the machine's `+`.
pub(crate) fn fleet_machine_name_span(area: LRect, agents: usize) -> (u16, u16) {
    let count_width =
        if agents == 0 { "nothing open".len() } else { agents.to_string().len() } as u16;
    let start = area.x + FLEET_INDENT;
    let end = fleet_machine_add_span(area).map_or(area.right(), |(x, _)| x - 1);
    (start, end.saturating_sub(count_width + 1).max(start))
}

/// A machine row's `+`: open a folder on *that* machine as a new workspace.
///
/// In the column the project rows put their own `+` in, so the two read as one
/// control at two scales — a project's starts an agent in it, a machine's
/// starts a project on it. It is the shortest route to a folder on a server:
/// `n` asks which machine first, and this row has already said.
pub fn fleet_machine_add_span(area: LRect) -> Option<(u16, u16)> {
    fleet_controls_fit(area).then(|| (area.right() - 5, area.right() - 4))
}

/// Cells of a chat's title kept clear of its tags on a narrow fleet row.
const FLEET_TITLE_KEEP: usize = 8;

/// What a run of [`fleet_tags`] is, so the row can colour it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagInk {
    Role,
    Label,
    Origin,
    /// The worktree it was moved from.
    Moved,
}

/// A role's colour. One slot each, so a fleet sorted by eye reads by colour
/// before it reads by word.
fn role_color(role: &str, theme: &Theme) -> Color {
    match role {
        "lead" => theme.accent,
        "worker" => theme.ok,
        "loop" => theme.info,
        "watch" => theme.attention,
        _ => theme.ink,
    }
}

/// A label's colour: fixed for the four suggestions, and for any other label a
/// slot chosen by its name, so `#infra` is the same colour on every row and on
/// every client.
fn label_color(label: &str, theme: &Theme) -> Color {
    match label {
        "review" => theme.info,
        "blocked" => theme.danger,
        "bug" => theme.attention,
        "idea" => theme.ok,
        other => {
            let slots = [theme.accent, theme.info, theme.ok, theme.attention];
            // FNV-1a: stable across builds and platforms, unlike `Hash`.
            let h =
                other.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
            slots[h as usize % slots.len()]
        }
    }
}

/// Paint [`fleet_tags`] runs from `x`: the role as a filled chip in its colour,
/// each label in its own, the origin faint.
///
/// The chip is what makes a role read as a tag rather than as the end of the
/// title: `codex lead #review` was three words of one sentence, and a filled
/// cell is the one shape no agent's title can draw.
fn put_tags(
    buf: &mut Buffer,
    mut x: u16,
    y: u16,
    tags: &[(String, TagInk)],
    bound: u16,
    bg: Color,
    theme: &Theme,
) {
    for (t, kind) in tags {
        let word = t.trim().trim_start_matches('#');
        if *kind == TagInk::Role {
            // The gap before a chip stays on the row's ground; only the chip
            // itself is filled.
            let lead = t.len() - t.trim_start_matches(' ').len() - 1;
            put_str(buf, x, y, &t[..lead], bound, Pen::new(theme.ink, bg));
            let pen = Pen { fg: theme.ground, bg: role_color(word, theme), bold: true };
            put_str(buf, x + lead as u16, y, &t[lead..], bound, pen);
            x += t.chars().count() as u16;
            continue;
        }
        let pen = match kind {
            TagInk::Label if word.starts_with('+') => Pen::new(theme.muted, bg),
            TagInk::Label => Pen::new(label_color(word, theme), bg),
            TagInk::Moved => Pen::new(theme.worktree, bg),
            _ => Pen::new(theme.faint, bg),
        };
        put_str(buf, x, y, t, bound, pen);
        x += t.chars().count() as u16;
    }
}

/// The most cells a role's chip spends on a row, padding aside. Every built-in
/// fits; a `[[roles]]` word up to 24 long is cut with `…`, so a nested row
/// keeps room for its title.
const ROLE_CELLS: usize = 8;

/// A role as a row draws it: whole if it fits [`ROLE_CELLS`], else cut.
fn short_role(r: &str) -> String {
    if r.chars().count() <= ROLE_CELLS {
        return r.to_string();
    }
    let mut s: String = r.chars().take(ROLE_CELLS - 1).collect();
    s.push('…');
    s
}

/// A chat's role, labels and origin as fleet-row runs, at most `room` cells.
/// The role carries a cell of padding each side, which is its chip.
///
/// Gives way in a fixed order as the column narrows: every label, then a count
/// of them, then the origin, then the count, then the role.
fn fleet_tags(agent: &AgentDto, room: usize) -> Vec<(String, TagInk)> {
    let role = agent.role.as_deref().map(|r| (format!(" {} ", short_role(r)), TagInk::Role));
    // Where it came from outranks who started it: an agent listed away from the
    // folder it runs in is the one thing its row would otherwise get wrong.
    let origin = match &agent.moved_from {
        // The bare word where the name does not fit: that it moved is the half
        // the row must not lose.
        Some(from) => {
            let full = format!("from {from}");
            let fits = full.chars().count() <= room;
            Some((if fits { full } else { "moved".into() }, TagInk::Moved))
        }
        None => agent.origin.clone().map(|o| (o, TagInk::Origin)),
    };
    let labels: Vec<_> = agent.labels.iter().map(|l| (format!("#{l}"), TagInk::Label)).collect();
    let count =
        (!agent.labels.is_empty()).then(|| (format!("+{}", agent.labels.len()), TagInk::Label));
    // The person's own words outlast the daemon's note on who started it.
    let tries: [Vec<(String, TagInk)>; 7] = [
        role.iter().cloned().chain(labels.iter().cloned()).chain(origin.clone()).collect(),
        role.iter().cloned().chain(count.clone()).chain(origin.clone()).collect(),
        role.iter().cloned().chain(count).collect(),
        role.iter().cloned().chain(origin.clone()).collect(),
        role.iter().cloned().collect(),
        origin.into_iter().collect(),
        Vec::new(),
    ];
    for parts in tries {
        let mut runs = Vec::new();
        for (i, (t, k)) in parts.into_iter().enumerate() {
            runs.push((if i == 0 { t } else { format!(" {t}") }, k));
        }
        let w: usize = runs.iter().map(|(t, _)| t.chars().count()).sum();
        if w <= room {
            return runs;
        }
    }
    Vec::new()
}

/// The per-row jump button on BOOTH's fleet list.
///
/// One cell, where `[open]` took six. Every agent row carried `[open] [x]`, so
/// the right third of the column was the same two words stacked down the page,
/// and the titles they crowded were the part that differs from row to row.
pub const FLEET_OPEN_LABEL: &str = "↗";

/// A row's start button: an agent on a project row, a workspace on a machine
/// row.
pub const FLEET_ADD_LABEL: &str = "+";

/// The close button for a project or an individual chat.
pub const FLEET_CLOSE_LABEL: &str = "✕";

/// The narrowest fleet row that can afford the buttons: the sprite, a few cells
/// of title and the five cells `+ ↗ ✕` take. Below it the row is all title and
/// the keys are the only way, which is what it was before the buttons.
const FLEET_CONTROLS_MIN_W: u16 = FLEET_INDENT * 2 + SPRITE_W as u16 + 6 + 5;

fn fleet_controls_fit(area: LRect) -> bool {
    area.width >= FLEET_CONTROLS_MIN_W
}

/// Cells one level of the fleet's tree costs — a machine's projects sit under
/// its mark, and its agents under theirs.
const FLEET_INDENT: u16 = 2;

/// The shortest a project's name gets before the row drops a field to its right
/// rather than squeezing the name further.
const FLEET_MIN_NAME: u16 = 6;

/// Where `↗` sits on a fleet row: the same fixed column on every row, so the
/// buttons line up down the list and the drawing and the hit-test read one span.
///
/// `None` when the column is too narrow for buttons at all.
pub fn fleet_open_span(area: LRect) -> Option<(u16, u16)> {
    fleet_controls_fit(area).then(|| (area.right() - 3, area.right() - 2))
}

/// Chat close control shared by fleet painting and pointer resolution, in the
/// row's last cell.
pub fn fleet_chat_close_span(area: LRect) -> Option<(u16, u16)> {
    fleet_controls_fit(area).then(|| (area.right() - 1, area.right()))
}

/// What an empty project says where its agents would be.
pub const FLEET_NO_AGENTS: &str = "no agents";

/// Everything a project row puts on screen, resolved once.
///
/// The painter draws from this and the hit-test reads it, so a click cannot land
/// on a field the row did not draw — the same reason the machine and project
/// headers live in [`booth_rows`]' one sequence rather than being drawn on the
/// side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceLayout {
    /// The fold mark, `v` or `>`.
    pub mark_x: u16,
    /// The name — the span that selects and previews this workspace.
    pub name: (u16, u16),
    /// The `no agents` label, when this project has no child rows.
    pub content: Option<(u16, u16)>,
    /// Travel to this workspace. Kept separate from selection and folding so
    /// the row never changes structure when the user meant to open it.
    pub open: Option<(u16, u16)>,
    /// The start button and what it says.
    pub add: Option<((u16, u16), String)>,
    /// The close button, on the cursor's row only.
    ///
    /// **Only there**, which is the tab bar's rule for its own `[x]` and for
    /// the same reason: this one ends a workspace and everything running in it,
    /// and a destructive button sitting under a row you were not aiming at is a
    /// press away from being the wrong one. Its cell is the agents' `✕` column
    /// and stays empty on every other project row, so nothing moves when the
    /// cursor arrives.
    pub close: Option<(u16, u16)>,
}

/// Whether the fleet's `row`th line is laid out as the cursor's row.
///
/// **One answer, read by the painter and by the hit-test**: [`space_layout`]
/// puts `✕` on the cursor's row and on no other, and the two spelling the
/// condition out separately once let a press land on an `[x]` nothing had
/// drawn.
///
/// The focus half is not incidental to the layout, it is the reason for it. A
/// cursor belongs to the list that has the keyboard, and `✕` ends a workspace
/// and everything running in it: that is a button to put on the row you are
/// steering, not on the row a fleet you tabbed away from happens to remember.
pub fn fleet_cursor_row(view: &View, row: usize) -> bool {
    row == view.booth_sel && view.focus == Focus::AllAgents
}

/// Lay out one project row inside the fleet column.
///
/// The buttons sit in fixed columns at the right edge — `+` to start an agent,
/// `↗` to go there, `✕` to close it on the cursor's row — so they line up with
/// the agents' `↗ ✕` below them and never move. The name takes what is left,
/// and `no agents` goes before it is squeezed below [`FLEET_MIN_NAME`].
pub fn space_layout(area: LRect, space: &SpaceRow<'_>, _folded: bool, cursor: bool) -> SpaceLayout {
    let note = if space.agents.is_empty() { FLEET_NO_AGENTS } else { "" };
    // What the name will not go below. A *short* name is not squeezed at all,
    // which is the point of the `min`.
    let keep = (space.name.chars().count() as u16).min(FLEET_MIN_NAME);
    lay_out_row(area, keep, note, true, cursor)
}

/// [`space_layout`] for any row that is a name, a note and buttons. `place` is
/// false for one that is nowhere to go to or close, and has only its `+`.
///
/// `keep` is how many cells the name holds on to before the note goes.
fn lay_out_row(area: LRect, keep: u16, note: &str, place: bool, cursor: bool) -> SpaceLayout {
    let mark_x = area.x + FLEET_INDENT;
    let name_x = mark_x + 2;
    let fits = fleet_controls_fit(area);
    let add = fits.then(|| ((area.right() - 5, area.right() - 4), FLEET_ADD_LABEL.to_string()));
    let open = fleet_open_span(area).filter(|_| place);
    let close = (fits && cursor && place).then(|| (area.right() - 1, area.right()));
    let mut cur = match add {
        Some(((x, _), _)) => x - 1,
        None => area.right(),
    };

    let want = note.chars().count() as u16;
    let avail = cur.saturating_sub(name_x + keep);
    // `want > 0` matters: a row with no note asks for nothing here, and
    // `0 < avail` would otherwise give it a span of gap.
    let content = (want > 0 && want < avail).then(|| {
        cur -= want;
        let span = (cur, cur + want);
        cur -= 1;
        span
    });

    let name_end = cur.max(name_x);
    SpaceLayout { mark_x, name: (name_x, name_end), content, open, add, close }
}

/// A project's, a worktree's or the not-open row, resolved to what it says and
/// where. `None` for a machine or an agent, which lay themselves out.
///
/// The painter and the hit-test both come here, so a press lands on what is
/// drawn.
pub struct TreeRow {
    pub name: String,
    pub note: String,
    pub layout: SpaceLayout,
    /// Its fold mark, on a row that folds.
    pub folded: Option<bool>,
}

pub fn tree_row(area: LRect, row: &BoothRow<'_>, cursor: bool) -> Option<TreeRow> {
    let under = LRect::new(
        area.x + FLEET_INDENT,
        area.y,
        area.width.saturating_sub(FLEET_INDENT),
        area.height,
    );
    let (area, name, note, place, folded) = match row {
        BoothRow::Space { space, folded, tree: false, .. } => {
            return Some(TreeRow {
                name: space.name.to_string(),
                note: FLEET_NO_AGENTS.to_string(),
                layout: space_layout(area, space, *folded, cursor),
                folded: Some(*folded),
            });
        }
        BoothRow::Space { space, folded, .. } => {
            (under, space.tree_name(), tree_note(space), true, Some(*folded))
        }
        BoothRow::Project { space, trees, folded, .. } => {
            let name = space.checkout.map_or(space.name, |c| &c.project).to_string();
            (area, name, format!("{trees} worktrees"), true, Some(*folded))
        }
        BoothRow::Closed { count, tree, .. } => {
            // Shortened rather than scrolled: the number is what it is for.
            let full = not_open(*count, *tree);
            let room = under.width.saturating_sub(FLEET_INDENT + 2 + 6) as usize;
            let short =
                if *tree { format!("{count} more…") } else { format!("{count} trees…") };
            let name = if full.chars().count() <= room { full } else { short };
            (under, name, String::new(), false, None)
        }
        BoothRow::Machine { .. } | BoothRow::Agent { .. } => return None,
    };
    // Branches of one project start alike, so a worktree's name is the last
    // thing its row gives up.
    let keep = name.chars().count() as u16;
    let layout = lay_out_row(area, keep, &note, place, cursor);
    Some(TreeRow { name, note, layout, folded })
}

/// The worktrees on disk that are not open, beside open ones or on their own.
fn not_open(count: usize, beside: bool) -> String {
    match (beside, count) {
        (true, n) => format!("{n} more not open…"),
        (false, 1) => "1 worktree not open…".to_string(),
        (false, n) => format!("{n} worktrees not open…"),
    }
}

/// What a worktree has in it: files changed, commits not pushed — or, with
/// neither, that nothing is running there.
fn tree_note(space: &SpaceRow<'_>) -> String {
    let ahead = space.checkout.map_or(0, |c| c.ahead);
    let mut parts = Vec::new();
    if space.changes > 0 {
        parts.push(format!("±{}", space.changes));
    }
    if ahead > 0 {
        parts.push(format!("↑{ahead}"));
    }
    if parts.is_empty() && space.agents.is_empty() {
        return FLEET_NO_AGENTS.to_string();
    }
    parts.join(" ")
}

/// What one fleet row has for you, for the scrollbar's map.
///
/// Ordered by loudness, so the map can keep the loudest of the rows that share
/// one of its cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FleetNews {
    Nothing,
    /// A turn landed, or a clean exit, that you have not read.
    New,
    /// Blocked on you, or crashed while you were away.
    Ask,
}

fn agent_news(a: &AgentDto) -> FleetNews {
    match need_rank(a) {
        Some(0 | 1) => FleetNews::Ask,
        Some(_) => FleetNews::New,
        None => FleetNews::Nothing,
    }
}

/// A row's news. A folded project answers for the agents it hides, or folding
/// one would hide a question from the only place that still shows it.
fn row_news(row: &BoothRow<'_>) -> FleetNews {
    match row {
        BoothRow::Agent { row, .. } => agent_news(row.agent),
        BoothRow::Project { news, folded: true, .. } => *news,
        BoothRow::Space { space, folded: true, .. } => {
            space.agents.iter().map(|a| agent_news(a.agent)).max().unwrap_or(FleetNews::Nothing)
        }
        _ => FleetNews::Nothing,
    }
}

/// One cell of the fleet's scrollbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapCell {
    /// The loudest news among the rows this cell stands for.
    pub news: FleetNews,
    /// Some of those rows are on screen: the cell is part of the thumb.
    pub shown: bool,
    /// The row a press here moves the cursor to: the loudest of them, or the
    /// first when none has anything to say.
    pub target: usize,
}

/// The fleet's scrollbar as a map of the whole list, one cell per slice of it.
///
/// **A thumb that also says where the news is.** The tray answered "what needs
/// me" by drawing those rows a second time above the list; this answers it on
/// the border the list already has, at the place in the list where each one
/// actually is — including the rows scrolled out of view, which is the whole
/// reason the tray existed. Red is asking or crashed, blue is new, and the
/// muted run is what is on screen.
///
/// `None` while the whole list fits, when there is nothing to scroll to and
/// every row's own icon already says it.
pub fn fleet_map(cols: &BoothColumns, rows: &[BoothRow<'_>], first: usize) -> Option<Vec<MapCell>> {
    let v = cols.fleet_rows.height as usize;
    let len = rows.len();
    if v == 0 || len <= v {
        return None;
    }
    Some(
        (0..v)
            .map(|j| {
                let a0 = j * len / v;
                let a1 = ((j + 1) * len / v).max(a0 + 1);
                let (news, target) = (a0..a1)
                    .map(|i| (row_news(&rows[i]), i))
                    // Loudest first, then earliest: `max_by_key` keeps the last
                    // of equals, so the row index is negated into the key.
                    .max_by_key(|(n, i)| (*n, std::cmp::Reverse(*i)))
                    .unwrap_or((FleetNews::Nothing, a0));
                MapCell { news, shown: a1 > first && a0 < first + v, target }
            })
            .collect(),
    )
}

/// The column the map is drawn in: the fleet box's right border.
pub fn fleet_map_x(cols: &BoothColumns) -> u16 {
    cols.fleet_box.right().saturating_sub(1)
}

/// Which row a press on the fleet's scrollbar moves the cursor to.
pub fn booth_fleet_map_at(
    cols: &BoothColumns,
    rows: &[BoothRow<'_>],
    view: &View,
    x: u16,
    y: u16,
) -> Option<usize> {
    let area = cols.fleet_rows;
    if cols.fleet_box.width == 0 || x != fleet_map_x(cols) || y < area.y {
        return None;
    }
    let first = fleet_top(view.booth_first, area.height as usize, rows.len());
    fleet_map(cols, rows, first)?.get((y - area.y) as usize).map(|c| c.target)
}

/// Which fleet row is at `y`, as an index into `rows`.
///
/// Resolved through the identical scroll arithmetic the drawing uses, against
/// the identical row list, because BOOTH's list is not a flat one: machine and
/// project rows sit between the agents, and folding takes rows out of it
/// altogether. Both walk one sequence or neither can be trusted.
///
/// A machine or project row answers now, where it used to resolve to `None`.
/// That is not the old rule being dropped — it is the cursor no longer being an
/// agent index. What a press on one *means* is still decided per field, by
/// [`space_layout`] and by [`fleet_open_span`].
pub fn booth_fleet_row_at(
    cols: &BoothColumns,
    rows: &[BoothRow<'_>],
    view: &View,
    x: u16,
    y: u16,
) -> Option<usize> {
    let area = cols.fleet_rows;
    if area.height == 0 || !area.contains(x, y) {
        return None;
    }
    let first = fleet_top(view.booth_first, area.height as usize, rows.len());
    let i = first + (y - area.y) as usize;
    (i < rows.len()).then_some(i)
}

/// Rows the fleet keeps in view past the cursor, above and below it, while
/// the cursor walks: a tree is read by what comes next — the rest of this
/// project, the next machine — and a cursor on the last line shows none of it.
pub const FLEET_MARGIN: usize = 2;

/// The fleet row at the top of a window of `height` rows, moved from `first`
/// only as far as it takes to keep `sel` and [`FLEET_MARGIN`] rows around it
/// in view. The client stores it in [`View::booth_first`] when the cursor moves.
pub fn fleet_first(first: usize, sel: usize, height: usize, len: usize) -> usize {
    if height == 0 || len <= height {
        return 0;
    }
    // A short window cannot keep a margin on both sides and still move.
    let margin = FLEET_MARGIN.min(height.saturating_sub(1) / 2);
    let first = fleet_top(first, height, len);
    if sel < first + margin {
        sel.saturating_sub(margin)
    } else if sel + margin >= first + height {
        (sel + margin + 1 - height).min(len - height)
    } else {
        first
    }
}

/// [`View::booth_first`] as the screen shows it: clamped so the list never
/// scrolls past its own last row. The drawing, the scrollbar and the pointer
/// all read it through this, so a wheel and a cursor cannot disagree about
/// where the list starts.
pub fn fleet_top(first: usize, height: usize, len: usize) -> usize {
    if height == 0 || len <= height {
        return 0;
    }
    first.min(len - height)
}

/// The BOOTH page: the fleet on the left, the selected agent's screen in the
/// middle, and every machine's telemetry on the right.
///
/// Returns whether any sprite is moving, which gates the fast clock exactly as
/// the ALL AGENTS panel does — BOOTH is meant to be left open, so it must cost
/// nothing while every agent is resting.
fn draw_booth_page(
    buf: &mut Buffer,
    width: u16,
    geom: &Geom,
    scene: &Scene<'_>,
    view: &View,
    theme: &Theme,
) -> Painted {
    let cols = booth_columns_of(width, geom, view);
    let focused = view.focus == Focus::AllAgents;
    let rows = booth_rows(scene.spaces, scene.machines, &view.folds, &view.arrange);
    let spines = fleet_spines(&rows);
    let preview = booth_preview(&rows, view.booth_sel);
    let mut out = Painted::default();

    // ---- fleet column ----
    if cols.fleet_box.width > 0 {
        draw_box(
            buf,
            cols.fleet_box,
            &format!(" FLEET ({}) ", scene.all_agents.len()),
            theme.border(focused),
            theme.ground,
        );
        if let Some((x, _)) = fleet_new_span(cols.fleet_box) {
            put_str(
                buf,
                x,
                cols.fleet_box.y,
                FLEET_NEW_LABEL,
                cols.fleet_box.right(),
                Pen::new(theme.faint, theme.ground),
            );
        }
        if let Some((x, _)) = fleet_keys_span(cols.fleet_box) {
            let pen = if view.booth_keys {
                Pen { fg: theme.accent, bg: theme.ground, bold: true }
            } else {
                Pen::new(theme.faint, theme.ground)
            };
            put_str(buf, x, cols.fleet_box.y, FLEET_KEYS_LABEL, cols.fleet_box.right(), pen);
        }

        // The fleet list, scrolled to keep the cursor in view. The cursor is an
        // index into this list, folds included, so there is nothing to map.
        let area = cols.fleet_rows;
        if area.height > 0 {
            let visible = area.height as usize;
            let first = fleet_top(view.booth_first, visible, rows.len());
            let bound = area.x + area.width;
            for (i, row) in rows.iter().skip(first).take(visible).enumerate() {
                let y = area.y + i as u16;
                let cursor = fleet_cursor_row(view, first + i);
                match row {
                    BoothRow::Machine { label, agents, folded, .. } => {
                        let bg = if cursor { theme.row_bg(true) } else { theme.machine_band };
                        fill_row(buf, area.x, y, bound, bg);
                        put_str(
                            buf,
                            area.x,
                            y,
                            if *folded { ">" } else { "v" },
                            bound,
                            Pen::new(theme.faint, bg),
                        );
                        let (name_x, name_end) = fleet_machine_name_span(area, *agents);
                        let (text, moving) =
                            marquee(label, name_end.saturating_sub(name_x) as usize, view.tick);
                        out.wants_anim |= moving;
                        let pen = Pen { fg: theme.machine, bg, bold: true };
                        put_str(buf, name_x, y, &text, name_end, pen);
                        // A machine with nothing open says so where its count
                        // goes. It is the machine you most want to know is
                        // there — and a bare `0` reads as a machine that lost
                        // its agents rather than one you have not opened.
                        let text = match agents {
                            0 => "nothing open".to_string(),
                            n => n.to_string(),
                        };
                        let add = fleet_machine_add_span(area);
                        let end = add.map_or(bound, |(x, _)| x - 1);
                        let w = text.chars().count() as u16;
                        put_str(
                            buf,
                            end.saturating_sub(w),
                            y,
                            &text,
                            end,
                            Pen::new(theme.faint, bg),
                        );
                        if let Some((ax, ae)) = add {
                            let pen = if cursor {
                                Pen { fg: theme.accent, bg, bold: true }
                            } else {
                                Pen::new(theme.faint, bg)
                            };
                            put_str(buf, ax, y, FLEET_ADD_LABEL, ae, pen);
                        }
                    }
                    BoothRow::Space { .. } | BoothRow::Project { .. } | BoothRow::Closed { .. } => {
                        let Some(t) = tree_row(area, row, cursor) else { continue };
                        let tree = row.level() == 2;
                        // The project's band is what holds its worktrees
                        // together at a glance; the cursor's own ground wins.
                        let bg = match (cursor, tree) {
                            (false, false) => theme.project_band,
                            _ => theme.row_bg(cursor),
                        };
                        fill_row(buf, area.x, y, bound, bg);
                        put_str(
                            buf,
                            area.x,
                            y,
                            &spines[first + i],
                            bound,
                            Pen::new(theme.rule, bg),
                        );
                        let l = t.layout;
                        if let Some(folded) = t.folded {
                            // A fold hides rows, never a question: the mark
                            // takes the colour of the loudest thing behind it.
                            let fg = match row_news(row) {
                                FleetNews::Ask => theme.danger,
                                FleetNews::New => theme.info,
                                FleetNews::Nothing => theme.faint,
                            };
                            let mark = if folded { ">" } else { "v" };
                            put_str(buf, l.mark_x, y, mark, bound, Pen::new(fg, bg));
                        }
                        let (nx, ne) = l.name;
                        let (text, moving) =
                            marquee(&t.name, ne.saturating_sub(nx) as usize, view.tick);
                        out.wants_anim |= moving;
                        let pen = match row {
                            BoothRow::Closed { .. } => Pen::new(theme.muted, bg),
                            _ if tree => Pen::new(theme.worktree, bg),
                            _ => Pen { fg: theme.project, bg, bold: true },
                        };
                        put_str(buf, nx, y, &text, ne, pen);
                        // Dropped rather than cut when it cannot fit.
                        if let Some((cx, ce)) = l.content {
                            let changed = tree && t.note.starts_with('±');
                            let fg = if changed { theme.attention } else { theme.faint };
                            put_str(buf, cx, y, &t.note, ce, Pen::new(fg, bg));
                        }
                        // Brighter on the row the cursor is on: the buttons
                        // that answer the keys are the ones that look
                        // pressable, and the rest stay clickable.
                        if let Some(((ax, ae), label)) = &l.add {
                            let pen = if cursor {
                                Pen { fg: theme.accent, bg, bold: true }
                            } else {
                                Pen::new(theme.faint, bg)
                            };
                            put_str(buf, *ax, y, label, *ae, pen);
                        }
                        if let Some((ox, oe)) = l.open {
                            let pen = if cursor {
                                Pen { fg: theme.ink, bg, bold: true }
                            } else {
                                Pen::new(theme.faint, bg)
                            };
                            put_str(buf, ox, y, FLEET_OPEN_LABEL, oe, pen);
                        }
                        // In `danger`: it is the one press here that takes
                        // something away rather than adding or moving.
                        if let Some((cx, ce)) = l.close {
                            let pen = Pen { fg: theme.danger, bg, bold: true };
                            put_str(buf, cx, y, FLEET_CLOSE_LABEL, ce, pen);
                        }
                    }
                    BoothRow::Agent { row: agent, sel, depth, trail, last, .. } => {
                        let a = agent.agent;
                        let (icon, role, bold, animating) =
                            booth_icon(a.state, a.exited, a.unread, view.fast_tick);
                        let color = theme.role(role);
                        out.wants_fast_anim |= animating;
                        // This is the chat actually shown on the middle stage.
                        // Keep it highlighted while the cursor is on its
                        // project header or the keyboard is inside the stage.
                        let bg = theme.row_bg(cursor || Some(*sel) == preview);
                        fill_row(buf, area.x, y, bound, bg);
                        let spine = &spines[first + i];
                        put_str(buf, area.x, y, spine, bound, Pen::new(theme.rule, bg));
                        let branch = agent_branch(*depth, *trail, *last);
                        let bx = area.x + FLEET_INDENT * row.level() as u16;
                        // A subagent hangs off its parent's icon: the first
                        // level of the tree is the parent's own column.
                        let x = bx + branch.chars().count() as u16;
                        put_str(buf, bx, y, &branch, bound, Pen::new(theme.rule, bg));
                        put_str(buf, x, y, &icon, bound, Pen { fg: color, bg, bold });
                        // The buttons are in fixed columns and the title stops
                        // short of them, so a long title cannot run under the
                        // button and leave it unreadable on the row you are
                        // aiming at.
                        let open = fleet_open_span(area);
                        let close = fleet_chat_close_span(area);
                        let title_end = match open.or(close) {
                            Some((start, _)) => start.saturating_sub(1),
                            None => bound,
                        };
                        let title = agent_name(&a.title);
                        let tx = x + SPRITE_W as u16;
                        // The tags take what the title leaves, never the
                        // title's first few cells: the name is what you
                        // scan for, and the tags are what tell two apart.
                        let room = (title_end.saturating_sub(tx) as usize)
                            .saturating_sub(title.chars().count().min(FLEET_TITLE_KEEP) + 1);
                        let tags = fleet_tags(a, room);
                        let tags_w: usize = tags.iter().map(|(t, _)| t.chars().count()).sum();
                        let title_end = if tags.is_empty() {
                            title_end
                        } else {
                            title_end.saturating_sub(tags_w as u16 + 1)
                        };
                        let (text, moving) =
                            marquee(title, title_end.saturating_sub(tx) as usize, view.tick);
                        out.wants_anim |= moving;
                        put_str(buf, tx, y, &text, title_end, Pen::new(theme.ink, bg));
                        put_tags(buf, title_end + 1, y, &tags, bound, bg, theme);
                        if let Some((start, end)) = open {
                            let pen = if cursor {
                                Pen { fg: theme.ink, bg, bold: true }
                            } else {
                                Pen::new(theme.faint, bg)
                            };
                            put_str(buf, start, y, FLEET_OPEN_LABEL, end, pen);
                        }
                        if let Some((start, end)) = close {
                            let pen = if cursor {
                                Pen { fg: theme.danger, bg, bold: true }
                            } else {
                                Pen::new(theme.faint, bg)
                            };
                            put_str(buf, start, y, FLEET_CLOSE_LABEL, end, pen);
                        }
                    }
                }
            }

            // The scrollbar, on the border, as a map of the whole list; and
            // where in it the window is, on the bottom border.
            if let Some(map) = fleet_map(&cols, &rows, first) {
                let mx = fleet_map_x(&cols);
                for (j, cell) in map.iter().enumerate() {
                    let y = area.y + j as u16;
                    let (glyph, pen) = match cell.news {
                        FleetNews::Ask => {
                            ("━", Pen { fg: theme.danger, bg: theme.ground, bold: true })
                        }
                        FleetNews::New => {
                            ("━", Pen { fg: theme.info, bg: theme.ground, bold: true })
                        }
                        FleetNews::Nothing if cell.shown => {
                            ("┃", Pen::new(theme.muted, theme.ground))
                        }
                        FleetNews::Nothing => continue,
                    };
                    put_str(buf, mx, y, glyph, mx + 1, pen);
                }
                let last = (first + visible).min(rows.len());
                let at = format!(" {}–{last} of {} ", first + 1, rows.len());
                let foot = cols.fleet_box.y + cols.fleet_box.height.saturating_sub(1);
                let fx = cols.fleet_box.x + 2;
                if fx + at.chars().count() as u16 + 1 < cols.fleet_box.right() {
                    put_str(
                        buf,
                        fx,
                        foot,
                        &at,
                        cols.fleet_box.right(),
                        Pen::new(theme.faint, theme.ground),
                    );
                }
            }
        }
        // The order, on the bottom border whether or not the list scrolls:
        // faint while it is the tree, lit once it is anything else.
        if let Some((x, end)) = fleet_order_span(cols.fleet_box, view.arrange.order) {
            let foot = cols.fleet_box.y + cols.fleet_box.height.saturating_sub(1);
            let pen = if view.arrange.order == FleetOrder::Tree {
                Pen::new(theme.faint, theme.ground)
            } else {
                Pen { fg: theme.accent, bg: theme.ground, bold: true }
            };
            put_str(buf, x, foot, &fleet_order_label(view.arrange.order), end, pen);
        }
    }

    // ---- the stage ----
    //
    // Titled with the machine as well as the agent. Two projects routinely run
    // an agent of the same name, and on this page the two are one row apart, so
    // an unqualified title is how you type into the wrong host's pane.
    let selected = preview.and_then(|i| scene.all_agents.get(i));
    let title = match selected {
        Some(r) => {
            let machine = scene.machines.get(r.daemon).map(|m| m.label).unwrap_or("local");
            format!(" {} · {machine}:{} ", agent_name(&r.agent.title), r.workspace)
        }
        None => " STAGE ".to_string(),
    };
    draw_box(
        buf,
        cols.stage_box,
        &ellipsize(&title, cols.stage_box.width.saturating_sub(2) as usize),
        theme.border(view.focus == Focus::Stage),
        theme.ground,
    );

    // ---- compute column ----
    let cluster = cluster::cluster(scene.machines);
    if cols.compute_box.width > 0 {
        draw_box(buf, cols.compute_box, " COMPUTE ", theme.rule, theme.ground);
        if let Some(c) = &cluster {
            cluster::draw_count(buf, cols.compute_box, c, theme);
        }
        out.wants_anim |= draw_compute(buf, cols.compute_rows, scene.machines, view, theme);
    } else if let Some(c) = &cluster {
        cluster::draw_line(buf, cols.stage_box, c, theme);
    }

    out
}

/// What the level meter will stretch to, and what it will shrink to before it
/// goes altogether.
///
/// Elastic rather than fixed, because a fixed six vanished at a 23-cell column —
/// a perfectly ordinary width — and the meter is the scannable half of the row:
/// the number says how loaded a machine is and the bar is what you read without
/// reading. Below three cells it can no longer say anything a percentage does
/// not, so that is where it stops.
///
const COMPUTE_METER_MAX: u16 = 8;
const COMPUTE_METER_MIN: u16 = 3;

/// The shortest a machine's name is allowed to get before the row starts
/// dropping the fields to its right instead of squeezing it further.
const COMPUTE_MIN_NAME: u16 = 6;

/// A collapsed machine occupies exactly its summary row. Expanded machines
/// reuse the SYSTEM stack and a trailing blank row. Drawing and hit testing
/// share this height so expansion cannot move a click onto another machine.
pub fn compute_machine_h(m: &MachineRow<'_>, view: &View) -> u16 {
    if view.folds.machine_expanded(m.label) && m.live {
        1 + system_rows_used(&system_gauges(m.sys, &view.net, &view.disks)) + 1
    } else {
        1
    }
}

/// Which machine's block contains `y`, as an index into `machines`.
///
/// Answers for the block's rows as well as the summary, because a press on a
/// machine's own meters meaning nothing — while the name one row up folds it —
/// is a dead zone the pointer has no way to know about.
pub fn booth_compute_machine_at(
    cols: &BoothColumns,
    machines: &[MachineRow<'_>],
    view: &View,
    x: u16,
    y: u16,
) -> Option<usize> {
    let area = cluster::compute_layout(cols.compute_rows, machines, view).machines;
    if x < area.x || x >= area.x + area.width || y < area.y || y >= area.y + area.height {
        return None;
    }
    let bottom = area.y + area.height;
    let mut top = area.y;
    for i in booth_machine_order(machines).into_iter().skip(view.booth_compute_scroll) {
        let m = &machines[i];
        // `draw_compute`'s own stop. Without it the walk carries on past the
        // foot of the column and the machine after a clipped one answers for
        // rows it never had.
        if top >= bottom {
            break;
        }
        let h = compute_machine_h(m, view);
        if y < top + h {
            return Some(i);
        }
        // The full height either way, because that is what the drawing
        // advanced by — and after a clip it is what carries `top` past the
        // floor so the loop above stops there, exactly as the drawing did.
        top += h;
    }
    None
}

/// The cluster, then one summary per machine; expansion reuses the existing
/// SYSTEM renderer.
fn draw_compute(
    buf: &mut Buffer,
    area: LRect,
    machines: &[MachineRow<'_>],
    view: &View,
    theme: &Theme,
) -> bool {
    let mut anim = false;
    let cluster = cluster::cluster(machines);
    let layout = cluster::layout_of(area, cluster.as_ref(), view);
    if let (Some(c), Some(y)) = (&cluster, layout.head) {
        let up = c.counted > 0;
        let row = Summary {
            name: cluster::CLUSTER_LABEL,
            name_fg: if up { theme.ink } else { theme.faint },
            open: !view.folds.cluster_folded(),
            agents: up.then_some(c.agents),
            value: if up { headline(&c.read(), theme) } else { away(theme) },
            value_w: 0,
        };
        anim |= draw_compute_summary(buf, area, y, &row, view, theme);
        cluster::draw_gauges(buf, area, &layout, c, view.cluster_pick, theme);
    }

    // With no cluster there is nothing to have picked a reading on, and nothing
    // to unpick it with.
    let pick = view.cluster_pick.filter(|_| layout.head.is_some());
    let values: Vec<Value> = machines.iter().map(|m| machine_value(m, pick, view, theme)).collect();
    // One width for the column, so the counts and the meters line up whatever
    // the readings beside them are.
    let value_w = values.iter().map(value_width).max().unwrap_or(0);

    let area = layout.machines;
    let bottom = area.y + area.height;
    let mut y = area.y;

    for d in booth_machine_order(machines).into_iter().skip(view.booth_compute_scroll) {
        let m = &machines[d];
        if y >= bottom {
            break;
        }
        let expanded = view.folds.machine_expanded(m.label);
        let row = machine_summary(m, expanded, values[d].clone(), value_w, theme);
        anim |= draw_compute_summary(buf, area, y, &row, view, theme);

        // Rows left under the summary for whatever this machine puts there.
        let room = bottom.saturating_sub((y + 1).min(bottom));
        if expanded && m.live {
            // Indented, so the stack visibly belongs to the name above it
            // rather than reading as four more machines. `draw_system` keeps
            // its own all-or-none rule per gauge, which is what stops a label
            // being stranded above the fold without its trace — and its return
            // is deliberately *not* read: `y` advances by what the hit test
            // will walk, and the two used to be two copies of one sum that
            // agreed only while nothing clipped.
            let gauges = LRect::new(area.x + 2, y + 1, area.width.saturating_sub(2), room);
            if gauges.height > 0 {
                let gs = system_gauges(m.sys, &view.net, &view.disks);
                draw_system(buf, gauges, m.sys, &gs, theme);
            }
        }
        y += compute_machine_h(m, view);
    }
    anim
}

/// What a COMPUTE row reads on the right: the words, each in its colour, and the
/// level its meter draws. `None` is no meter.
type Value = (Vec<(String, Color)>, Option<f32>);

fn value_width(v: &Value) -> u16 {
    v.0.iter().map(|(s, _)| s.chars().count() as u16).sum()
}

/// The busiest reading, named.
fn headline(read: &MachineRead, theme: &Theme) -> Value {
    let p = read.pressure();
    (vec![(format!("{} {:>3.0}%", p.label, p.pct), theme.role(load_role(p.pct)))], Some(p.pct))
}

/// A machine that is away says the word instead, in the colour you notice
/// without reading. Its gauges would go on animating from telemetry nobody is
/// taking any more, and a moving trace is a strong claim to be alive — so there
/// is no meter either, and no block under it.
fn away(theme: &Theme) -> Value {
    (vec![("away".to_string(), theme.attention)], None)
}

/// What a machine's row reads: the picked reading, or its busiest.
fn machine_value(
    m: &MachineRow<'_>,
    pick: Option<cluster::Reading>,
    view: &View,
    theme: &Theme,
) -> Value {
    match pick {
        _ if !m.live => away(theme),
        Some(r) => cluster::machine_reading(m.sys, r, theme),
        None => headline(&machine_read(m.sys, &view.disks), theme),
    }
}

fn machine_summary<'a>(
    m: &MachineRow<'a>,
    open: bool,
    value: Value,
    value_w: u16,
    theme: &Theme,
) -> Summary<'a> {
    Summary {
        name: m.label,
        name_fg: if m.live { theme.machine } else { theme.faint },
        open,
        agents: m.live.then_some(m.agents),
        value,
        value_w,
    }
}

/// One row of COMPUTE: a machine's, or the cluster's.
struct Summary<'a> {
    name: &'a str,
    name_fg: Color,
    open: bool,
    /// `None` while it is away: the last count it sent is not one to repeat.
    agents: Option<usize>,
    value: Value,
    /// The least room to leave the value, so a column of them lines up.
    value_w: u16,
}

fn draw_compute_summary(
    buf: &mut Buffer,
    area: LRect,
    y: u16,
    row: &Summary<'_>,
    view: &View,
    theme: &Theme,
) -> bool {
    let bound = area.x + area.width;
    fill_row(buf, area.x, y, bound, theme.ground);

    let (words, level) = &row.value;
    let mut x = bound.saturating_sub(value_width(&row.value));
    for (s, fg) in words {
        put_str(buf, x, y, s, bound, Pen::new(*fg, theme.ground));
        x += s.chars().count() as u16;
    }

    let name_x = area.x + 2;
    // left edge of the leftmost right-hand field so far
    let mut next = bound.saturating_sub(value_width(&row.value).max(row.value_w));

    // The count before the meter, and deliberately: the meter is the reading
    // drawn a second way, and how many agents a machine is running is a fact
    // that appears nowhere else on this page.
    let count = row.agents.map_or("·".to_string(), |n| n.to_string());
    let cw = count.chars().count() as u16;
    if next > name_x + COMPUTE_MIN_NAME + cw {
        let count_x = next - 1 - cw;
        put_str(buf, count_x, y, &count, next, Pen::new(theme.faint, theme.ground));
        next = count_x;
    }

    let meter_w = next.saturating_sub(name_x + COMPUTE_MIN_NAME + 1).min(COMPUTE_METER_MAX);
    if let Some(pct) = level.filter(|_| meter_w >= COMPUTE_METER_MIN) {
        let meter_x = next - 1 - meter_w;
        draw_meter(buf, meter_x, y, meter_w, pct, theme.role(load_role(pct)), theme);
        next = meter_x;
    }

    let mark = if row.open { "v" } else { ">" };
    put_str(buf, area.x, y, mark, bound, Pen::new(theme.faint, theme.ground));
    let room = next.saturating_sub(name_x).saturating_sub(1);
    let (text, moving) = marquee(row.name, room as usize, view.tick);
    put_str(buf, name_x, y, &text, next, Pen::new(row.name_fg, theme.ground));
    moving
}

/// A level meter: `cells` wide, filled in proportion to `pct`.
///
/// Filled cells only. The empty half is the plot ground [`gauge_trace`] already
/// draws its traces on, so a meter and a trace read as the same kind of object
/// instead of one of them being written in a second alphabet.
fn draw_meter(buf: &mut Buffer, x: u16, y: u16, cells: u16, pct: f32, color: Color, theme: &Theme) {
    fill_row(buf, x, y, x + cells, theme.surface);
    let filled = ((pct / 100.0) * cells as f32).round().clamp(0.0, cells as f32) as usize;
    let bar: String = std::iter::repeat_n('█', filled).collect();
    put_str(buf, x, y, &bar, x + cells, Pen::new(color, theme.surface));
}

/// Paint one row's background across a span.
fn fill_row(buf: &mut Buffer, x0: u16, y: u16, bound: u16, bg: Color) {
    for x in x0..bound {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(" ");
            cell.set_bg(bg);
        }
    }
}

/// Where the streamed pane goes. The one measurement that crosses the wire.
///
/// Page-dependent, because the Docker page puts the pane in the logs column
/// beside its list rather than across the whole stage. The daemon is told this
/// as the pane connection's `cols`/`rows`, so a page that gets it wrong sends
/// frames the wrong shape.
pub fn stage_rect(cols: u16, rows: u16, view: &View) -> Rect {
    let geom = page_geom(cols, rows, view);
    if view.page == Page::Docker {
        return to_rect(docker_logs_inner(geom.stage_box, view.docker_w));
    }
    if view.page == Page::Booth {
        return to_rect(booth_columns_of(cols, &geom, view).stage_inner);
    }
    to_rect(geom.stage_inner)
}

/// The interior of the Docker page's logs box: the stage minus the list column,
/// minus the box border, minus the row of action hints.
///
/// Public because a selection is clipped to the column it began in, and this is
/// that column — a drag over the logs that wrapped at the band's edge instead
/// would carry a container name onto the front of every line it copied.
pub fn docker_logs_inner(stage_box: LRect, pref: Option<u16>) -> LRect {
    let list_w = tree_width_with(stage_box.width, pref);
    LRect::new(
        stage_box.x + list_w + 1,
        stage_box.y + 1,
        stage_box.width.saturating_sub(list_w + 2),
        stage_box.height.saturating_sub(3),
    )
}

/// How many rows the diff body gets: the stage interior, less the hint row.
pub fn diff_body_rows(cols: u16, rows: u16, view: &View) -> u16 {
    stage_rect(cols, rows, view).height.saturating_sub(1)
}

/// The GIT page's list column.
///
/// Wider than [`tree_width`]'s 16–40, because a history row is four things
/// where a tree row is one: lane glyphs, a short sha, a ref chip and a summary.
/// At 40 cells the summary was down to a dozen characters, which is a column of
/// ellipses.
/// The narrowest the GIT page's REFS/HISTORY column is drawn.
const GIT_LIST_MIN_W: u16 = 30;

fn git_list_width(band_w: u16, pref: Option<u16>) -> u16 {
    let room = band_w.saturating_sub(MIN_STAGE_W);
    match pref {
        Some(w) => w.clamp(GIT_LIST_MIN_W, room.max(GIT_LIST_MIN_W)).min(room),
        None => (band_w / 3).clamp(GIT_LIST_MIN_W, 52).min(room),
    }
}

/// The GIT page's three boxes: REFS over HISTORY on the left, the body right.
pub struct GitColumns {
    pub refs_box: LRect,
    pub refs_rows: LRect,
    pub hist_box: LRect,
    pub hist_rows: LRect,
    pub body_box: LRect,
}

/// Split the band into the page's boxes.
///
/// REFS takes a share rather than a constant, for the reason [`tree_width`]
/// does: on a tall terminal the branch list should not be a third of the
/// screen, and on a short one HISTORY must still have rows. The floor is what
/// keeps the graph usable — below it REFS collapses to nothing and the page
/// degrades to history alone, which is the same way every other surface here
/// gives up its side column.
pub fn git_columns(band: LRect, pref: Option<u16>) -> GitColumns {
    let list_w = git_list_width(band.width, pref);
    let body_w = band.width.saturating_sub(list_w);

    // The floor check comes first, and it has to: `clamp` panics when its low
    // bound exceeds its high one, and on a short band `band.height / 2` is
    // below `GIT_REFS_MIN_H`. Written the other way round this crashed the TUI
    // out of raw mode on any terminal under 14 rows — every path onto the page
    // reaches here, including the hit test and a resize while already on it.
    let refs_h = if band.height < GIT_REFS_MIN_H + GIT_HIST_MIN_H {
        0
    } else {
        // A third to REFS: enough for the working-tree row, a heading and a few
        // branches, never more than half the column.
        (band.height / 3).clamp(GIT_REFS_MIN_H, band.height / 2)
    };
    let hist_h = band.height.saturating_sub(refs_h);

    let refs_box = LRect::new(band.x, band.y, list_w, refs_h);
    let hist_box = LRect::new(band.x, band.y + refs_h, list_w, hist_h);
    let inner = |b: LRect| {
        LRect::new(b.x + 1, b.y + 1, b.width.saturating_sub(2), b.height.saturating_sub(2))
    };
    GitColumns {
        refs_rows: inner(refs_box),
        refs_box,
        hist_rows: inner(hist_box),
        hist_box,
        body_box: LRect::new(band.x + list_w, band.y, body_w, band.height),
    }
}

/// The diff, drawn from the parsed patch.
///
/// The daemon ran this text through syntect's diff grammar; the marker tint is
/// what that grammar produces for `+`, `-` and `@@` lines, and it is the whole
/// of what a diff's colour says. Real syntax highlighting of the *content*
/// arrives with the editor.
fn draw_diff_page(buf: &mut Buffer, geom: &Geom, diff: Option<&DiffView>, theme: &Theme) {
    draw_diff_in(buf, geom.stage_box, diff, true, theme);
}

/// The diff, in whatever box it was given.
///
/// Split out from [`draw_diff_page`] so the GIT page's body is the *same*
/// renderer rather than a second one: two diff views would drift in their
/// colours, their gutter and their hint row, and the one on the newer page
/// would be the one nobody noticed had fallen behind. `placeholder` is what an
/// empty box says, since "no diff yet" means something different on each page.
pub fn draw_diff_in(
    buf: &mut Buffer,
    outer: LRect,
    diff: Option<&DiffView>,
    focused: bool,
    theme: &Theme,
) {
    let Some(diff) = diff else {
        draw_box(buf, outer, " DIFF ", theme.rule, theme.ground);
        return;
    };
    let title = diff.kind.as_ref().map(DiffKind::title).unwrap_or_else(|| "diff".into());
    draw_box(buf, outer, &format!(" {title} "), theme.border(focused), theme.ground);

    let inner = LRect::new(
        outer.x + 1,
        outer.y + 1,
        outer.width.saturating_sub(2),
        outer.height.saturating_sub(2),
    );
    let bound = inner.x + inner.width;
    // One row at the bottom for the key hints, the way the pane's own footer
    // worked — the keys here are not the workbench's, so the workbench footer
    // cannot carry them.
    let body = inner.height.saturating_sub(1);
    let cursor_row = diff.cursor_row();

    // How wide the two number columns are here, which depends on this patch and
    // on this box. Zero on a narrow body, where the text needs every cell.
    let nums = diff.numbers_w(inner.width);
    let digits = diff.digits as usize;
    let text_x = inner.x + DIFF_GUTTER_W + nums;
    let text_w = inner.width.saturating_sub(DIFF_GUTTER_W + nums) as usize;

    for (row, idx) in (diff.scroll..diff.rows.len()).enumerate().take(body as usize) {
        let y = inner.y + row as u16;
        let line = &diff.rows[idx];
        let anchor = diff.anchors.get(idx).copied().flatten();
        let on_cursor_hunk =
            anchor.is_some_and(|(f, h, _)| (f, h) == (diff.cursor.file, diff.cursor.hunk));
        let is_picked = diff.mode == DiffMode::Lines
            && anchor.is_some_and(|(f, h, l)| {
                (f, h) == (diff.cursor.file, diff.cursor.hunk) && diff.picked.contains(&l)
            });
        let selected = Some(idx) == cursor_row;
        let bg = theme.row_bg(selected);
        for x in inner.x..bound {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_bg(bg);
            }
        }
        // The hunk under the cursor, and any line picked out of it, are marked
        // in the gutter rather than by colour alone: this view is already three
        // colours deep and a fourth would not read.
        //
        // A file card is the exception, and it has to be: its own fold arrow is
        // already `>` when the file is shut, and a cursor marker beside it drew
        // `>>`. The card takes the colour instead — the glyph it wears anyway
        // goes accent when the cursor is on it, so the row is still marked
        // without two arrows meaning two different things one cell apart.
        let on_card = matches!(line, DiffRow::File { .. });
        let gutter = if on_card {
            " "
        } else if is_picked {
            "#"
        } else if selected {
            ">"
        } else if on_cursor_hunk && diff.mutable() {
            "|"
        } else {
            " "
        };
        let gutter_fg = if is_picked { theme.ok } else { theme.accent };
        put_str(buf, inner.x, y, gutter, bound, Pen::new(gutter_fg, bg));

        match line {
            // The file card's head. It spans the whole width rather than
            // starting after the number columns: it is about the file, not
            // about any line in it, and lining it up with the code would hide
            // the one row that says where you are.
            DiffRow::File { path, added, removed, note, folded } => {
                let mark = if *folded { ">" } else { "v" };
                let tail = format!("+{added} -{removed}");
                let tail_w = (tail.width() as u16).min(inner.width);
                let mut x = inner.x + DIFF_GUTTER_W;
                let mark_fg = if selected { theme.accent } else { theme.faint };
                put_str(buf, x, y, mark, bound, Pen { fg: mark_fg, bg, bold: selected });
                x += 2;
                let room = bound.saturating_sub(tail_w + 1).saturating_sub(x) as usize;
                let name = ellipsize(path, room);
                put_str(
                    buf,
                    x,
                    y,
                    &name,
                    bound.saturating_sub(tail_w + 1),
                    Pen { fg: theme.ink, bg, bold: true },
                );
                if let Some(note) = note {
                    let at = x + name.width() as u16 + 1;
                    put_str(
                        buf,
                        at,
                        y,
                        note,
                        bound.saturating_sub(tail_w + 1),
                        Pen::new(theme.attention, bg),
                    );
                }
                // Two colours in one token, so the shape of the change reads
                // before the numbers do.
                let plus = format!("+{added}");
                put_str(buf, bound.saturating_sub(tail_w), y, &plus, bound, Pen::new(theme.ok, bg));
                put_str(
                    buf,
                    bound.saturating_sub(tail_w) + plus.width() as u16,
                    y,
                    &format!(" -{removed}"),
                    bound,
                    Pen::new(theme.danger, bg),
                );
            }
            DiffRow::Rule => {
                let rule: String =
                    "\u{2500}".repeat(inner.width.saturating_sub(DIFF_GUTTER_W) as usize);
                put_str(buf, inner.x + DIFF_GUTTER_W, y, &rule, bound, Pen::new(theme.rule, bg));
            }
            // With numbers on, the `@@` ranges are already drawn down the side
            // of every line below, so the separator carries only the thing they
            // do not: the function the hunk is in. Without them it keeps the
            // literal header, which is then the only orientation there is.
            DiffRow::Hunk { old, new, section } => {
                if nums > 0 {
                    put_str(
                        buf,
                        inner.x + DIFF_GUTTER_W,
                        y,
                        &format!("{:>w$} {:>w$} \u{2502}", "...", "...", w = digits),
                        bound,
                        Pen::new(theme.faint, bg),
                    );
                    // The leading space keeps the section over the *code*, not
                    // over the markers: a context line reads `│ line27`, so a
                    // separator reading `│line27` sits one cell to its left and
                    // the column stops being a column.
                    let text = ellipsize(&format!(" {section}"), text_w);
                    put_str(buf, text_x, y, &text, bound, Pen::new(theme.accent, bg));
                } else {
                    let head = if section.is_empty() {
                        format!("@@ -{old} +{new} @@")
                    } else {
                        format!("@@ -{old} +{new} @@ {section}")
                    };
                    let text = ellipsize(&head, text_w);
                    put_str(buf, text_x, y, &text, bound, Pen::new(theme.accent, bg));
                }
            }
            DiffRow::Line { old, new, origin, text } => {
                if nums > 0 {
                    let side = |n: &Option<usize>| match n {
                        Some(n) => format!("{n:>digits$}"),
                        None => " ".repeat(digits),
                    };
                    put_str(
                        buf,
                        inner.x + DIFF_GUTTER_W,
                        y,
                        &format!("{} {} \u{2502}", side(old), side(new)),
                        bound,
                        Pen::new(theme.faint, bg),
                    );
                }
                let (marker, fg) = match origin {
                    Origin::Context => (' ', theme.ink),
                    Origin::Added => ('+', theme.ok),
                    Origin::Removed => ('-', theme.danger),
                    Origin::NoNewline => ('\\', theme.faint),
                };
                // The marker travels with the text rather than sitting in the
                // gutter, so a line dragged out of this view still pastes as a
                // patch line — `crate::selection` clips the copy to exactly
                // here, which is what `gutter_w` is for.
                let body = ellipsize(&format!("{marker}{text}"), text_w);
                put_str(buf, text_x, y, &body, bound, Pen::new(fg, bg));
            }
            DiffRow::Note(text) => {
                let text = ellipsize(text, text_w);
                put_str(buf, text_x, y, &text, bound, Pen::new(theme.faint, bg));
            }
        }
    }

    if inner.height > 0 {
        let y = inner.y + inner.height - 1;
        let (text, fg) = match &diff.notice {
            Some(n) => (n.clone(), theme.danger),
            None => (diff.hints(), theme.faint),
        };
        for x in inner.x..bound {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_bg(theme.ground);
            }
        }
        put_str(
            buf,
            inner.x,
            y,
            &ellipsize(&text, inner.width as usize),
            bound,
            Pen::new(fg, theme.ground),
        );
    }
}

/// One tab's chip: what it reads and where it sits.
///
/// The label is built here and nowhere else, because the draw and the click
/// have to agree to the column. The daemon's version kept the two apart and
/// left a comment warning that the hit box drifts off the button when they
/// disagree — which is a note about a bug waiting to happen, not a design.
pub fn tab_label(i: usize, tab: &Tab<'_>, active: bool) -> String {
    // `!` when something inside wants you — the same signal the tab bar has
    // always carried, for every worktree the chip stands for.
    let attention = tab.asks;
    // A host badge only where it disambiguates. With one daemon connected every
    // tab would carry the same word, which is noise in the narrowest row.
    let host = tab.host.map(|h| format!("{h}:")).unwrap_or_default();
    let name = format!("{}:{host}{}{}", i + 1, tab.name, if attention { " !" } else { "" });
    // A machine that is not answering takes one of the two padding columns as a
    // marker rather than growing the chip. Width is load-bearing here: chips
    // that changed size as machines came and went would slide the whole strip
    // sideways under the pointer, and `tab_close_span` measures this very
    // string to find the `[x]`. Same reason the `!` is a character and not just
    // a colour — colour is the first thing a terminal, a theme or a screenshot
    // loses.
    let mark = if tab.live { ' ' } else { TAB_AWAY_MARK };
    // Bracketed when it is the one you are on, and only then carrying `[x]`,
    // because it is the only workspace the button could mean.
    if active {
        format!("[{mark}{name} {TAB_CLOSE_MARK} ]")
    } else {
        format!(" {mark}{name}  ")
    }
}

/// What a chip wears while its machine is not answering.
///
/// A dot rather than a word: it sits in a column the chip already reserved for
/// padding, so nothing on the busiest row of the interface moves when a laptop
/// closes.
pub const TAB_AWAY_MARK: char = '·';

/// The close button on the active chip. One press arms it and the next carries
/// it out — see [`Overlay::Confirm`]'s `CloseWorkspace`, which is what the
/// click opens.
pub const TAB_CLOSE_MARK: &str = "[x]";

/// Absolute extent of the active chip's `[x]`, when that chip is on screen.
///
/// Derived from the label [`tab_label`] built, not from a second guess at the
/// layout: the daemon kept the two apart and left a comment warning that the
/// hit box drifts off the button, which is a bug waiting rather than a design.
pub fn tab_close_span(
    area: &LRect,
    tabs: &[Tab<'_>],
    view: &View,
    daemons: usize,
) -> Option<(u16, u16)> {
    let active = chip_of(view, active_chip(view)?);
    let (start, end) = (*tab_strip(area, tabs, view, daemons).spans.get(active)?)?;
    let tab = tabs.get(active)?;
    let p = tab_order(view, tabs.len()).iter().position(|&t| t == active).unwrap_or(active);
    let len = tab_label(p, tab, true).chars().count() as u16;
    let w = TAB_CLOSE_MARK.chars().count() as u16;
    // The label ends ` [x] ]`, so the mark sits two columns in from its right
    // edge. Measured off the string the drawing built rather than guessed at,
    // which is the whole reason both go through `tab_label`.
    let bstart = start + len.saturating_sub(w + 2);
    (bstart + w <= end).then_some((bstart, bstart + w))
}

/// Columns the label field of the spaces button reserves — the longest space
/// name there is, so the control does not change width as you move between
/// them. `docker` at the time of writing.
fn spaces_label_w() -> u16 {
    Page::ORDER.iter().map(|p| p.label().len() as u16).max().unwrap_or(6)
}

/// The chevron that says the button opens a list, in ASCII.
///
/// Not `▾`. That codepoint is East-Asian-ambiguous and renders two cells wide in
/// some terminals, which does not look wrong — it shifts every cell after it on
/// the row, and this row is measured to the column.
pub const SPACES_MARK: &str = "v";

/// Columns the bar holds for the spaces button, whatever it currently reads.
///
/// The button's *ink* is as wide as the space it names — `[git v]` is seven
/// cells and `[agents v]` is ten — but the columns are reserved at the widest,
/// and the ink is right-aligned inside them. So the chip strip's bound does not
/// move as you switch space, and no button is padded to make that true. The
/// blank is outside the brackets, where it reads as the gap before a control
/// rather than a hole inside one.
fn spaces_region_w() -> u16 {
    Page::ORDER.iter().map(|p| p.label().len() as u16).max().unwrap_or(6) + spaces_frame_w()
}

/// `[`, a gap, the chevron, `]` — everything the button is besides its word.
fn spaces_frame_w() -> u16 {
    3 + SPACES_MARK.len() as u16
}

/// The spaces button — `[agents v]` — right-aligned before the machines button.
///
/// **One control where there were two.** The spaces used to be a rail down the
/// left edge at wide terminal sizes and a row of six buttons on this bar at
/// narrow ones, which is two spellings of one piece of state and a layout that
/// rearranged itself as the terminal crossed 154 columns. This is neither: it is
/// the same control at every width, and it costs at most ten columns of a row
/// that has them where the buttons cost 51 and the rail cost 14 columns of
/// *screen* off the one page that could least afford them.
///
/// The span is the ink, not the reservation — a click lands on the button you
/// can see rather than on the blank held open beside it. [`spaces_region_w`] is
/// what [`tabbar_cluster`] reserves.
///
/// `None` when the bar is too narrow to carry it, on the same terms the buttons
/// were dropped on: the chips say where you are, and this is a pointer spelling
/// of keys that already exist.
pub fn spaces_button_span(area: &LRect, view: &View, daemons: usize) -> Option<(u16, u16)> {
    let start = spaces_region_x(area, daemons)?;
    let w = spaces_word(view).len() as u16 + spaces_frame_w();
    let end = start + spaces_region_w();
    Some((end - w, end))
}

/// Where the reserved columns start, and `None` when the bar cannot afford them.
fn spaces_region_x(area: &LRect, daemons: usize) -> Option<u16> {
    /// Columns kept for the chips; below this the row is tabs only.
    const MIN_TABS: u16 = 12;
    // Laid out leftwards from the machines button, the leftmost of the controls
    // that are about the client rather than a project. There is nothing between
    // the two clusters any more: SETTINGS used to sit here, and now sits in the
    // footer.
    let (mx, _) = machines_span(area, daemons);
    let x0 = mx.saturating_sub(2 + spaces_region_w());
    (x0 >= tabbar_chips_x0(area) + MIN_TABS).then_some(x0)
}

/// The word the button carries: the space you are on, or `views` while you are
/// somewhere that is not one — so the control never claims you are in a space
/// you are not.
fn spaces_word(view: &View) -> &'static str {
    if view.page.is_space() {
        view.page.label()
    } else {
        "views"
    }
}

/// What the spaces button reads.
///
/// Built in one place because the drawing and [`spaces_button_span`] have to
/// agree to the column, the same reason [`tab_label`] is.
pub fn spaces_label(view: &View) -> String {
    format!("[{} {SPACES_MARK}]", spaces_word(view))
}

/// The spaces menu's rows: every space, its badge, and a mark on the one you
/// are on. Index-aligned with [`Page::ORDER`], which is what the choice reads.
pub fn spaces_menu_rows(
    view: &View,
    ws: Option<&WorkspaceDetail>,
    usage: Option<&usage::Usage>,
) -> Vec<String> {
    let lw = spaces_label_w() as usize;
    Page::ORDER
        .iter()
        .map(|p| {
            let here = if *p == view.page { ">" } else { " " };
            let shortcut = match p {
                Page::Agents => format!("{} w", view.prefix),
                Page::Files => "alt-o".into(),
                Page::Git => "alt-r".into(),
                Page::Docker => "alt-c".into(),
                Page::Docs => "alt-m".into(),
                _ => String::new(),
            };
            let badge = page_badge(*p, ws, usage).map(|(text, _)| text).unwrap_or_default();
            format!("{here}{:<lw$}  {shortcut:<10} {badge}", p.label())
        })
        .collect()
}

/// Which chip the bar draws as the one you are on, if any.
///
/// `None` while BOOTH has the screen: BOOTH and a workspace are alternatives,
/// not layers, so no chip is bracketed there or the bar would claim you were in
/// two places at once. One function because the label, the width the strip
/// reserves for it and the colour it is painted in all have to agree.
pub fn active_chip(view: &View) -> Option<usize> {
    (view.page != Page::Booth).then_some(view.tab)
}

/// Columns the chips keep before the bar hands any of them to the buttons.
///
/// Under this the right-hand cluster is dropped instead and the chips take the
/// whole row: on a bar that narrow the tabs are the only thing left worth
/// drawing, and `[+ new]` is a second spelling of a key.
const MIN_STRIP: u16 = 24;

/// The chip strip's own scroll buttons, one at each end of it.
pub const TAB_PREV_LABEL: &str = "‹";
pub const TAB_NEXT_LABEL: &str = "›";

/// Cells one arrow reserves: the arrow, how many tabs are behind it (two
/// digits) and the marks they carry, as in `‹ 12 ▲●`.
const ARROW_W: u16 = 7;

/// Both arrows plus the column of gap each keeps from the chips.
const ARROWS_W: u16 = 2 * (ARROW_W + 1);

/// The narrowest strip worth putting arrows on: below this they would take more
/// than they give back.
const MIN_CHIP: u16 = 12;

/// The bar's fixed right-hand cluster: the machine count, the space buttons
/// where the bar carries them, `[+ host]` and `[+ new]`.
///
/// This is the reservation the chips cannot cross, and it is why they scroll.
/// The rule used to run the other way — the chips took the columns they wanted
/// and each control was dropped as they reached it — so the client with the most
/// projects was the one with no `[+ new]` to open another, and the chips it
/// spent those columns on ran off the right edge where no pointer can reach
/// them. Fixed furniture first; what is left is the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cluster {
    /// Leftmost column anything in it occupies, and so where the chips stop.
    /// The bar's right edge when the whole cluster has been dropped.
    pub left: u16,
    /// The bar is wide enough to keep the machines button and `[+ new]`.
    pub buttons: bool,
}

impl Cluster {
    /// Where the chips stop, exclusive — a column short of the cluster, so the
    /// two can never share a cell.
    pub fn chip_bound(&self, area: &LRect) -> u16 {
        if self.left < area.x + area.width {
            self.left - 1
        } else {
            self.left
        }
    }
}

/// Work out what the bar can afford to keep at this width.
///
/// Each control is weighed against the columns it actually costs the chips, not
/// against the cluster as a whole. The spaces button bounds the strip before it
/// scrolls, so where the bar carries it the machines button and `[+ new]` sit
/// right of that bound and are free — dropping them would hand the chips
/// nothing.
///
/// It used to have a third thing to weigh: the machine count hung off the
/// *left* of whichever cluster was there and had to be dropped separately. It
/// is the machines button now, so there is one less control on the row and one
/// less rule here.
pub fn tabbar_cluster(area: &LRect, daemons: usize) -> Cluster {
    let x0 = tabbar_chips_x0(area);
    let edge = area.x + area.width;
    // The reservation, not the ink: the chips stop where the columns held for
    // the button start, so a shorter space name leaves a wider gap rather than
    // moving the strip.
    let spaces = spaces_region_x(area, daemons);
    let anchor = spaces.unwrap_or_else(|| machines_span(area, daemons).0);
    let buttons = spaces.is_some() || anchor >= x0 + MIN_STRIP;
    if !buttons {
        return Cluster { left: edge, buttons: false };
    }
    Cluster { left: anchor, buttons }
}

/// Where the workspace chips sit, and the arrows that reach the ones that do
/// not fit.
///
/// One structure rather than a span function and a scroll rule kept apart,
/// because the drawing and [`crate::hit::at`] have to agree to the column — the
/// same reason [`tab_label`] is built in one place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabStrip {
    /// One entry per tab, in order, and `None` for a chip the strip has
    /// scrolled past or has no room for. Index-aligned so a span still says
    /// *which* workspace it belongs to once the strip is scrolled.
    pub spans: Vec<Option<(u16, u16)>>,
    /// `‹`, and the workspace it reaches: the last one off the left edge.
    pub prev: Option<((u16, u16), usize)>,
    /// `›`, and the first one off the right edge.
    pub next: Option<((u16, u16), usize)>,
}

/// What an arrow says about the tabs behind it: the arrow, how many, and a mark
/// for each kind of news among them — `▲` something is asking, `●` a turn
/// landed you have not read — as runs to paint.
///
/// **The count and the marks are the point of the arrow.** `[<] [>]` said
/// there was more, and nothing about whether any of it needed you, so an agent
/// asking in tab nine was invisible from tab two. Only machines we are hearing
/// from, for the reason the chips' own `!` is.
pub fn tab_arrow_runs(tabs: &[Tab<'_>], prev: bool) -> Vec<(String, Role)> {
    let ask = tabs.iter().any(|t| t.live && t.asks);
    let new = tabs.iter().any(|t| t.live && t.unread);
    let marks: Vec<(String, Role)> =
        [ask.then(|| ("▲".to_string(), Role::Danger)), new.then(|| ("●".to_string(), Role::Info))]
            .into_iter()
            .flatten()
            .collect();
    let n = (" ".to_string() + &tabs.len().min(99).to_string(), Role::Faint);
    let mut out = Vec::new();
    if prev {
        out.push((TAB_PREV_LABEL.to_string(), Role::Accent));
        out.push(n);
        if !marks.is_empty() {
            out.push((" ".into(), Role::Faint));
            out.extend(marks);
        }
    } else {
        out.extend(marks.iter().cloned());
        out.push((n.0.trim_start().to_string(), Role::Faint));
        if !marks.is_empty() {
            out.last_mut().unwrap().0.insert(0, ' ');
        }
        out.push((" ".into(), Role::Faint));
        out.push((TAB_NEXT_LABEL.to_string(), Role::Accent));
    }
    out
}

/// Lay the chips out inside the columns [`tabbar_cluster_left`] leaves them.
///
/// Scrolled to keep the active chip whole, only far enough — the same policy as
/// [`first_visible`], for the same reason: a strip that recentres on every
/// switch is one you cannot read. The scroll is *derived* from which tab is
/// active rather than kept on the [`View`], because the strip has a cursor and
/// deriving it is what stops the drawing and the hit test from drifting apart.
/// That is also what the arrows mean: they are the pointer's spelling of
/// `alt-<` / `alt->`, and each one selects the nearest workspace the strip is
/// not showing, which is the press that brings it into view.
///
/// Takes the whole [`View`] rather than `view.tab`, because a chip's *width*
/// depends on more than which tab is active: while BOOTH is up none of them is
/// bracketed, and sizing one as though it were left every chip right of it
/// hit-testable four columns from where it was painted.
pub fn tab_strip(area: &LRect, tabs: &[Tab<'_>], view: &View, daemons: usize) -> TabStrip {
    let x0 = tabbar_chips_x0(area);
    let bound = tabbar_cluster(area, daemons).chip_bound(area);
    let mut out = TabStrip { spans: vec![None; tabs.len()], ..Default::default() };
    if tabs.is_empty() || bound <= x0 {
        return out;
    }
    // Laid out by *position* — the fleet's order, see [`tab_order`] — and
    // reported by tab, so a span still names its workspace.
    let order = tab_order(view, tabs.len());
    let pos = |t: usize| order.iter().position(|&o| o == t).unwrap_or(0);
    // The scroll follows the tab you are on, and on BOOTH the project under
    // the fleet's cursor: walking the fleet walks the strip with it, without
    // leaving BOOTH. The bracketing follows what the bar actually paints.
    let anchor = match view.page {
        Page::Booth => view.booth_tab.unwrap_or(view.tab),
        _ => view.tab,
    };
    let active = pos(chip_of(view, anchor.min(tabs.len() - 1)));
    let bracketed = active_chip(view).map(|i| chip_of(view, i.min(tabs.len() - 1)));
    let widths: Vec<u16> = order
        .iter()
        .enumerate()
        .map(|(p, &t)| tab_label(p, &tabs[t], Some(t) == bracketed).chars().count() as u16)
        .collect();
    let total: u32 = widths.iter().map(|w| *w as u32).sum();
    let strip_w = bound - x0;

    // The arrows cost columns, so they exist only where they can earn them:
    // more than one workspace, not all of them fitting, and a strip wide enough
    // to still show a chip once they have taken their end of it.
    let arrows = order.len() > 1 && total > strip_w as u32 && strip_w > ARROWS_W + MIN_CHIP;
    let usable = if arrows { strip_w - ARROWS_W } else { strip_w };
    // The chips start past `‹` when there are arrows: one arrow at each end,
    // so each points at the side its tabs are hidden on.
    let x0 = if arrows { x0 + ARROW_W + 1 } else { x0 };
    let right = x0 + usable;

    let mut first = 0;
    while first < active {
        let used: u32 = widths[first..=active].iter().map(|w| *w as u32).sum();
        if used <= usable as u32 {
            break;
        }
        first += 1;
    }

    // From `first`, in order, until the columns run out. The last one may be
    // clipped exactly as the drawing clips it, so a chip that is half on screen
    // is clickable across the half that is.
    let mut x = x0;
    let mut last = first;
    for (p, w) in widths.iter().enumerate().skip(first) {
        if x >= right {
            break;
        }
        out.spans[order[p]] = Some((x, (x + w).min(right)));
        last = p;
        x += w;
    }

    if arrows {
        let px = x0 - (ARROW_W + 1);
        out.prev = first.checked_sub(1).map(|p| ((px, px + ARROW_W), order[p]));
        out.next = (last + 1 < order.len()).then(|| ((bound - ARROW_W, bound), order[last + 1]));
    }
    out
}

/// The `[+ new]` and machines buttons, when there is room for them.
///
/// They sit together because the two are the same gesture at different scales —
/// one adds a project, the other adds a machine full of them — and both put
/// tabs in the bar they sit on. They are dropped together, and only on a bar too
/// narrow for [`tabbar_cluster`] to reserve them a place; above that width the
/// chips scroll rather than push, so how many workspaces are open no longer
/// decides whether you can open another.
///
/// The machines label is owned rather than `&'static` now that it counts, so
/// this hands back strings and the caller matches on which span it is rather
/// than on the text.
pub fn tabbar_buttons(area: &LRect, daemons: usize) -> Vec<(String, u16, u16)> {
    if !tabbar_cluster(area, daemons).buttons {
        return Vec::new();
    }
    let (nx, nend) = tabbar_new_span(area);
    let (mx, mend) = machines_span(area, daemons);
    vec![(TAB_NEW_LABEL.to_string(), nx, nend), (machines_label(daemons), mx, mend)]
}

/// The BOOTH chip, leftmost on the tab bar.
///
/// On the bar rather than in the spaces menu because BOOTH is a peer of the
/// workspaces, not a view of one — the bar answers "which of my things am I
/// looking at", and "all of them, everywhere" is an answer to that question and
/// not to "which view of this project".
pub const TAB_BOOTH_LABEL: &str = "booth";

/// The rule between the BOOTH chip and the workspace chips.
///
/// BOOTH is a peer of the workspaces rather than one of them — it is every
/// project on every machine, and they are one project each — and on a row of
/// look-alike chips that distinction was carried by nothing but a space. The
/// glyph is the one [`draw_box`] rules the rest of the workbench with, so it is
/// single-width wherever the boxes are.
pub const TAB_SEP: &str = "│";

/// The narrowest bar worth ruling.
///
/// The same width the right-hand cluster gives up at, and for the same reason:
/// below it the chips are the only thing left worth drawing, and two columns of
/// rule are two columns of project name. At 24 columns it cost `a-project` its
/// last letter.
const SEP_MIN_W: u16 = 52;

/// Where the workspace chips start: clear of the BOOTH chip and its rule.
///
/// One function because [`tab_strip`] lays the chips out from here and
/// [`tabbar_cluster`] measures the strip against it, and a separator that moved
/// one of them and not the other would put a chip under the rule.
pub fn tabbar_chips_x0(area: &LRect) -> u16 {
    match tabbar_sep_x(area) {
        Some(x) => x + 2,
        None => tabbar_booth_span(area).1 + 1,
    }
}

/// The rule's own column, a space clear of the BOOTH chip, or `None` on a bar
/// too narrow to spend two columns saying what a space already says.
pub fn tabbar_sep_x(area: &LRect) -> Option<u16> {
    (area.width >= SEP_MIN_W).then(|| tabbar_booth_span(area).1 + 1)
}

/// Extent of the BOOTH chip. Always drawn, at every width: it is the only way
/// back to BOOTH with a pointer, since the spaces menu deliberately does not
/// carry it.
pub fn tabbar_booth_span(area: &LRect) -> (u16, u16) {
    let x = area.x + 1;
    // `[ booth ]` / `  booth  ` — same shape as a workspace chip, so the row does
    // not move when it becomes the active one.
    (x, x + TAB_BOOTH_LABEL.len() as u16 + 4)
}

fn booth_chip(active: bool, attention: bool) -> String {
    let mark = if attention { "!" } else { " " };
    if active {
        format!("[ {TAB_BOOTH_LABEL}{mark}]")
    } else {
        format!("  {TAB_BOOTH_LABEL}{mark} ")
    }
}

/// The machines control: what it says depends on how many there are.
///
/// **One control where there were two.** `[+ host]` and an `N hosts` count sat
/// beside each other and both opened the MACHINES picker — the same box, whose
/// rows are the machines already here and what dropping one takes. Two widgets
/// for one action, and the count had to be dropped on a rule of its own because
/// it hung off the left of whatever furniture was there.
///
/// So the label follows the state instead. At one machine it is an offer, and
/// `1 host` would be a label for a fact that needs no label; past one it is the
/// roll call, which is the thing worth pressing — you go there to let a machine
/// go as much as to add one.
pub fn machines_label(daemons: usize) -> String {
    if daemons > 1 {
        format!("[{daemons} hosts]")
    } else {
        TAB_HOST_LABEL.to_string()
    }
}

/// Extent of `[+ new]`, hard against the right edge.
pub fn tabbar_new_span(area: &LRect) -> (u16, u16) {
    let bound = area.x + area.width;
    let x = bound.saturating_sub(TAB_NEW_LABEL.len() as u16 + 1);
    (x, x + TAB_NEW_LABEL.len() as u16)
}

/// Extent of the machines control, one column left of `[+ new]`.
pub fn machines_span(area: &LRect, daemons: usize) -> (u16, u16) {
    let w = machines_label(daemons).chars().count() as u16;
    let x = tabbar_new_span(area).0.saturating_sub(w + 1);
    (x, x + w)
}

/// The tab bar.
fn draw_tabbar(
    buf: &mut Buffer,
    geom: &Geom,
    tabs: &[Tab<'_>],
    daemons: usize,
    view: &View,
    theme: &Theme,
) {
    let area = &geom.tabbar;
    let bound = area.x + area.width;
    for x in area.x..bound {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.set_symbol(" ");
            cell.set_bg(theme.ground);
        }
    }
    // BOOTH first: it is the leftmost thing on the bar and the only pointer
    // route back to it, since the spaces menu does not carry it.
    {
        let active = view.page == Page::Booth;
        // Machines we are hearing from only, for the same reason the chips
        // below do it: BOOTH's marker is a promise that going there shows you
        // something that needs you now.
        let attention = tabs.iter().any(|t| t.live && t.asks);
        let (fg, bg) =
            if active { (theme.ground, theme.accent) } else { (theme.muted, theme.ground) };
        let fg = if attention && !active { theme.danger } else { fg };
        let (hx, _) = tabbar_booth_span(area);
        put_str(
            buf,
            hx,
            area.y,
            &booth_chip(active, attention),
            bound,
            Pen { fg, bg, bold: active },
        );
    }
    // The rule that says BOOTH is not one of the chips beside it.
    if let Some(sx) = tabbar_sep_x(area) {
        put_str(buf, sx, area.y, TAB_SEP, bound, Pen::new(theme.rule, theme.ground));
    }
    let strip = tab_strip(area, tabs, view, daemons);
    let order = tab_order(view, tabs.len());
    for ((i, tab), span) in tabs.iter().enumerate().zip(&strip.spans) {
        let Some((x, end)) = *span else { continue };
        // Numbered by where it sits, so `alt-3` is the third chip you see.
        let p = order.iter().position(|&t| t == i).unwrap_or(i);
        // Only a machine we are hearing from gets to claim your attention. The
        // counts behind `!` are a snapshot taken when the link died, and a red
        // chip for a workspace on a shut laptop is a summons to somewhere you
        // cannot go.
        let attention = tab.live && tab.asks;
        let active = active_chip(view).map(|t| chip_of(view, t)) == Some(i);
        let (fg, bg) =
            if active { (theme.ground, theme.accent) } else { (theme.muted, theme.ground) };
        let fg = if attention && !active {
            theme.danger
        } else if !tab.live && !active {
            theme.faint
        } else {
            fg
        };
        // BOOTH's cursor is in this project: the chip says so in ink and keeps
        // its width, so marking it slides nothing.
        let here = view.page == Page::Booth && view.booth_tab.map(|t| chip_of(view, t)) == Some(i);
        let (fg, bg) = if here { (theme.accent, theme.row_bg(true)) } else { (fg, bg) };
        // Clipped at the span's own end, not the bar's: the last chip on a full
        // strip stops where the arrows begin.
        let bold = active || here;
        put_str(buf, x, area.y, &tab_label(p, tab, active), end, Pen { fg, bg, bold });
    }
    // The arrows, and only the one that has somewhere to go. Their columns stay
    // reserved either way, so the strip does not resize under the pointer as it
    // scrolls — an arrow you can see is an arrow that moves you. Each says how
    // many tabs are behind it and what they hold; the right one is drawn hard
    // against its end, so its `›` sits where the strip stops.
    // By position, as the strip is laid out.
    let in_order: Vec<Tab<'_>> = order.iter().map(|&t| tabs[t]).collect();
    let visible: Vec<usize> = order
        .iter()
        .enumerate()
        .filter(|(_, &t)| strip.spans[t].is_some())
        .map(|(p, _)| p)
        .collect();
    for (prev, arrow) in [(true, strip.prev), (false, strip.next)] {
        let Some(((x, end), _)) = arrow else { continue };
        let hidden = match (prev, visible.first(), visible.last()) {
            (true, Some(&f), _) => &in_order[..f],
            (false, _, Some(&l)) => &in_order[l + 1..],
            _ => continue,
        };
        let runs = tab_arrow_runs(hidden, prev);
        let w: u16 = runs.iter().map(|(t, _)| t.chars().count() as u16).sum();
        let mut cx = if prev { x } else { end.saturating_sub(w) };
        for (t, role) in runs {
            let bold = matches!(role, Role::Accent | Role::Danger | Role::Info);
            put_str(buf, cx, area.y, &t, end, Pen { fg: theme.role(role), bg: theme.ground, bold });
            cx += t.chars().count() as u16;
        }
    }
    // The spaces, as one control. Drawn at its span, which is the ink rather
    // than the columns reserved for it — a shorter space name leaves the blank
    // outside the brackets instead of inside them.
    if let Some((x, _)) = spaces_button_span(area, view, daemons) {
        let bold = view.page.is_space();
        put_str(
            buf,
            x,
            area.y,
            &spaces_label(view),
            bound,
            Pen { fg: theme.ink, bg: theme.ground, bold },
        );
    }
    for (label, x, _) in tabbar_buttons(area, daemons) {
        put_str(buf, x, area.y, &label, bound, Pen::new(theme.faint, theme.ground));
    }
}

pub const TAB_NEW_LABEL: &str = "[+ new]";
pub const TAB_HOST_LABEL: &str = "[+ host]";

/// What a page wants to say about itself while you are somewhere else.
///
/// Deliberately only the counts a glance can act on: how many agents are
/// blocked, how many files changed, how many services are down. A number that
/// only means "there is stuff here" would be noise on a row this short.
///
/// [`spaces_menu_rows`] is the only caller. The tab bar used to wear the most
/// urgent of these on its spaces button, and before that a rail down the left
/// edge drew one per row; a badge you have to open a menu to see is the trade
/// that made, and what it bought was a control with no hole in it.
fn page_badge(
    page: Page,
    ws: Option<&WorkspaceDetail>,
    usage: Option<&usage::Usage>,
) -> Option<(String, Role)> {
    // The one badge that is not about this workspace, and the only one whose
    // source is a page rather than the workspace detail — an account limit is
    // the same on every tab.
    if page == Page::Usage {
        return usage.and_then(|u| usage::badge(&u.dto));
    }
    let ws = ws?;
    match page {
        Page::Agents => {
            let n = ws
                .agents
                .iter()
                .filter(|a| a.state == butai_protocol::api::AgentState::Waiting)
                .count();
            (n > 0).then(|| (format!("{n}!"), Role::Danger))
        }
        // The one signal on this rail that comes from outside the machine.
        // A conflict is blocking and says so in danger; being behind is not
        // blocking, but "someone pushed and you are working on stale main" has
        // nowhere else to live — every other page's badge is about work you
        // started yourself, and you cannot notice this one by looking.
        Page::Git => {
            let c = ws.changes.as_ref()?;
            if !c.conflicted.is_empty() {
                return Some((format!("{}!", c.conflicted.len()), Role::Danger));
            }
            (c.behind > 0).then(|| (format!("↓{}", c.behind), Role::Attention))
        }
        Page::Files => None,
        Page::Docker => None,
        Page::Docs => None,
        // SETTINGS and HELP badge nothing. Every badge on this rail is a count
        // of work waiting in *this project*; neither the client's configuration
        // nor its reference has such a number, and "there is stuff here" is
        // noise on a strip this wide. USAGE is handled above: its badge comes
        // from the roster rather than from this workspace, because an account
        // limit is the same on every tab. It is in the match only because the
        // table is total.
        Page::Diff | Page::Booth | Page::Settings | Page::Help | Page::Usage => None,
    }
}

/// AGENTS / PROCESSES / SYSTEM. Returns [`Painted::wants_anim`] for the rail:
/// whether anything on it is marquee-scrolling *or* running a working agent's
/// spinner and turn timer. Both move on [`View::tick`], so both are the same
/// question to the clock that has to be kept turning for them.
fn draw_left_rail(
    buf: &mut Buffer,
    geom: &Geom,
    ws: Option<&WorkspaceDetail>,
    sys: &SysDto,
    view: &View,
    theme: &Theme,
) -> bool {
    let mut scrolling = false;
    let focused = view.focus == Focus::Agents;
    draw_box(buf, geom.left_box, " AGENTS ", theme.border(focused), theme.ground);
    // `[+ agent]` on the box's own border, right-aligned and clear of the title.
    // The label names the pinned agent when there is one, because a pinned
    // button spawns on a single click and the label is the only place the user
    // can see what that click is about to do — so it is measured, not assumed:
    // a pinned name is a different width and the hit test right-aligns the same
    // string, so drawing the generic span here would offset the two.
    let label = agents_add_label(view.pinned_agent.as_deref(), geom.left_box);
    let (ax, _) = agents_add_span_for(geom, &label);
    put_str(
        buf,
        ax,
        geom.left_box.y,
        &label,
        geom.left_box.right(),
        Pen::new(theme.faint, theme.ground),
    );

    let agents: &[AgentDto] = ws.map(|w| w.agents.as_slice()).unwrap_or(&[]);
    let stage = staged_pane(ws, view);
    let rows = geom.agents_rows;
    // Enough agents to outgrow the section is the normal state of a busy
    // workspace, not an edge case: without the skip the list stopped at the
    // section's height and every agent past it was unreachable — the cursor
    // walked onto rows that were never drawn, so `j` looked like it had stopped
    // working.
    let tree = rail_list(agents, ws.map_or(SessionId(0), |w| w.id), view);
    let all = rows;
    // Under a worktree the agents sit one level in.
    let nested = tree.iter().any(|r| matches!(r, RailRow::Tree(_)));
    let rows = match nested {
        true => LRect::new(all.x + 2, all.y, all.width.saturating_sub(2), all.height),
        false => all,
    };
    let first = rail_first(view.agent_sel, tree.len(), rows.height);
    for (i, r) in tree.iter().skip(first).take(rows.height as usize).enumerate() {
        let r = match r {
            RailRow::Agent(r) => r,
            other => {
                let cursor = first + i == view.agent_sel && view.focus == Focus::Agents;
                let here = ws.map(|w| w.id);
                scrolling |= draw_rail_tree(buf, all, i as u16, other, here, cursor, view, theme);
                continue;
            }
        };
        let a = &agents[r.idx];
        // A folded row speaks for its whole family: the status is that of the
        // member that most needs you, the name and tags stay the parent's.
        let s = &agents[r.shows];
        let y = rows.y + i as u16;
        let cursor = first + i == view.agent_sel && view.focus == Focus::Agents;
        let (status, status_role, name_role, animating) = agent_status(
            s.state,
            s.exited,
            s.working_since_ms.map(secs_since),
            view.tick,
            s.unread,
        );
        // A working row is a spinner and a running clock, and `agent_status`
        // has always said so in its fourth return value — which this dropped on
        // the floor. It cost nothing while the loop repainted four times a
        // second no matter what, and it is the whole of the row the moment the
        // clock has to be asked for: an agent that says `◐ 1:07` would have sat
        // at `◐ 1:07` until the next keystroke.
        scrolling |= animating;
        // The agent's own spinner is dropped: `status` already says what it
        // would, and the row has no room to say it twice. See `agent_name`.
        let title = agent_name(&a.title);
        // The branch glyphs, then `+n` on a folded agent: how many are hidden
        // under it. Drawn as the row's pin, so they hold their columns while a
        // long name marquees past.
        let mut pin = agent_branch(r.depth.min(RAIL_DEPTH_MAX), r.trail, r.last);
        if r.depth > RAIL_DEPTH_MAX {
            // `├ ` and `└ ` are the same length, so this is the last branch.
            pin.replace_range(pin.len() - "└ ".len().., "… ");
        }
        if r.folded {
            pin.push_str(&format!("+{}", r.family));
        }
        let pin = pin.trim_end().to_string();
        let pin_w = if pin.is_empty() { 0 } else { pin.width() + 1 };
        let room = (rows.width as usize)
            .saturating_sub(2 + pin_w + status.width() + 1)
            .saturating_sub(title.chars().count().min(FLEET_TITLE_KEEP) + 1);
        let tags = fleet_tags(a, room);
        let tags_w: usize = tags.iter().map(|(t, _)| t.chars().count()).sum();
        let right = if tags.is_empty() {
            status.clone()
        } else {
            format!("{}{status}", " ".repeat(tags_w + 1))
        };
        scrolling |= draw_row(
            buf,
            rows,
            y,
            cursor,
            stage == Some(a.pane),
            &pin,
            title,
            theme.role(name_role),
            &right,
            theme.role(status_role),
            view.tick,
            theme,
        );
        if !pin.is_empty() {
            // The pin went down in the name's colour; the tree is furniture.
            let bound = (rows.x + rows.width).saturating_sub(right.width() as u16);
            put_str(buf, rows.x + 2, y, &pin, bound, Pen::new(theme.rule, theme.row_bg(cursor)));
        }
        if !tags.is_empty() {
            let right_edge = rows.x + rows.width;
            let tx = right_edge.saturating_sub(right.width() as u16);
            put_tags(buf, tx, y, &tags, right_edge, theme.row_bg(cursor), theme);
        }
    }
    if let Some(hint) = geom.agents_hint {
        let pinned = view.pinned_agent.is_some();
        draw_verb_footer(buf, hint, crate::verbs::agents_verbs(pinned), theme);
    }

    draw_section_sep(
        buf,
        geom.left_box,
        geom.procs_sep,
        " PROCESSES ",
        theme.border(view.focus == Focus::Processes),
        theme.ground,
    );
    // `[+ term]` on the separator itself, opposite the section's name.
    let (px, _) = procs_add_span(geom);
    put_str(
        buf,
        px,
        geom.procs_sep,
        PROCS_ADD_LABEL,
        geom.left_box.right(),
        Pen::new(theme.faint, theme.ground),
    );
    let procs: &[ProcessDto] = ws.map(|w| w.processes.as_slice()).unwrap_or(&[]);
    let rows = geom.procs_rows;
    let first = rail_first(view.proc_sel, procs.len(), rows.height);
    for (i, p) in procs.iter().skip(first).take(rows.height as usize).enumerate() {
        let y = rows.y + i as u16;
        let cursor = first + i == view.proc_sel && view.focus == Focus::Processes;
        let (status, color) = proc_status(p, theme);
        scrolling |= draw_row(
            buf,
            rows,
            y,
            cursor,
            stage == Some(p.pane),
            "",
            &p.name,
            theme.ink,
            &status,
            color,
            view.tick,
            theme,
        );
    }
    if let Some(hint) = geom.procs_hint {
        draw_verb_footer(buf, hint, crate::verbs::procs_verbs(), theme);
    }

    if geom.system_rows.height > 0 {
        draw_section_sep(buf, geom.left_box, geom.system_sep, " SYSTEM ", theme.rule, theme.ground);
        draw_system(buf, geom.system_rows, sys, &view.gauges, theme);
    }
    scrolling
}

/// A worktree's row on the AGENTS rail: `v` on the one you are in, `>` on the
/// others, with what is in it at the right edge, and `▲` or `●` when somebody in
/// there is asking or has finished.
#[allow(clippy::too_many_arguments)]
fn draw_rail_tree(
    buf: &mut Buffer,
    area: LRect,
    line: u16,
    row: &RailRow,
    here: Option<SessionId>,
    cursor: bool,
    view: &View,
    theme: &Theme,
) -> bool {
    let y = area.y + line;
    let bg = theme.row_bg(cursor);
    let RailRow::Tree(i) = row else {
        let text = not_open(view.rail_closed, !view.rail_trees.is_empty());
        let ink = theme.faint;
        return draw_row(buf, area, y, cursor, false, "", &text, ink, "", ink, view.tick, theme);
    };
    let t = &view.rail_trees[*i];
    let open = here == Some(t.id);
    // Its agents are listed right below when it is open, and speak for
    // themselves there.
    let mark = match (open, t.asks, t.unread) {
        (false, true, _) => Some(("▲", theme.danger)),
        (false, false, true) => Some(("●", theme.info)),
        _ => None,
    };
    let count = (!open && t.agents > 0).then(|| t.agents.to_string());
    let words: Vec<String> =
        [Some(t.note.clone()).filter(|n| !n.is_empty()), count].into_iter().flatten().collect();
    let words = words.join(" ");
    let mut right = words.clone();
    if mark.is_some() {
        right = format!("  {words}");
    }
    let ink = if t.note.starts_with(['±', '↑']) { theme.attention } else { theme.faint };
    let scrolling = draw_row(
        buf,
        area,
        y,
        cursor,
        false,
        "",
        &t.name,
        theme.worktree,
        &right,
        ink,
        view.tick,
        theme,
    );
    let end = area.x + area.width;
    put_str(buf, area.x, y, if open { "v" } else { ">" }, end, Pen::new(theme.faint, bg));
    if let Some((glyph, fg)) = mark {
        let x = end.saturating_sub(right.width() as u16);
        put_str(buf, x, y, glyph, end, Pen { fg, bg, bold: true });
    }
    scrolling
}

/// One entry in the SYSTEM section, in the order it is drawn.
///
/// Carrying what a gauge *is* rather than which row it landed on is what lets
/// the section grow: the rows were `0` and `1` are CPU and RAM, `2` and up are
/// GPUs" until network arrived, at which point that arithmetic silently opened
/// the wrong monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gauge {
    Cpu,
    Ram,
    Gpu(usize),
    /// One network interface, by its index into [`SysDto::net`] — the daemon's
    /// own list, not the filtered one.
    ///
    /// Indexing the daemon's list rather than the drawn subset is what keeps the
    /// policy in one place: [`system_gauges`] decides which interfaces appear,
    /// and everything downstream resolves an index without needing to know how
    /// that decision was made or repeating it.
    Net(usize),
    /// One mounted filesystem, by its index into [`SysDto::disks`] — the
    /// daemon's own list, not the filtered one, and for the same reason
    /// [`Gauge::Net`] carries one: [`disk_mounts`] decides which mounts appear
    /// and everything downstream resolves an index without repeating it.
    Disk(usize),
}

/// Throughput below which the network trace stops autoscaling, so a quiet
/// minute is not amplified into a mountain range.
const NET_FLOOR_BPS: f32 = 64.0 * 1024.0;

/// Throughput below which a link is drawn as silent rather than as traffic.
///
/// A machine that is doing nothing is not sending nothing: ssh keepalives, mDNS,
/// ARP and a VPN's probes keep a few hundred bytes a second moving on every
/// interface that is up. Autoscaling turns that into a full-height trace the
/// moment it is the largest thing in the window, which is why an idle rail drew
/// a line — the fix is a floor in absolute units, below which the row is blank.
///
/// Four kilobytes a second is chosen to sit above that background chatter and
/// below anything a person would call a transfer.
const NET_IDLE_BPS: f32 = 4.0 * 1024.0;

/// Interfaces `NetMode::All` will draw before it stops.
///
/// A laptop has one and this never bites; a docker host here has three real
/// links behind twenty veths and eight bridges, and a Kubernetes node is worse.
/// The rail is shared with two lists, so the cap is what keeps a machine with an
/// unusual number of interfaces from turning SYSTEM into the whole rail. Naming
/// them explicitly overrides it — that is a request, not a discovery.
pub const NET_GAUGE_MAX: usize = 3;

/// Which interfaces are worth drawing, as indices into `sys.net`.
///
/// This is policy, and it lives here rather than in the daemon on purpose: the
/// daemon publishes every interface with what it *is*, and each client decides.
/// Loopback and the container bridges are skipped because their bytes are
/// counted again on whatever they egress from — on a box where the agents talk
/// to a local daemon, `lo` alone would dwarf the real link.
pub fn net_ifaces(sys: &SysDto, select: &NetSelect) -> Vec<usize> {
    let usable = |n: &NetDto| {
        n.carrier && !matches!(n.kind, NetKind::Loopback | NetKind::Bridge | NetKind::Veth)
    };
    let busiest_first = |a: &usize, b: &usize| {
        let (x, y) = (&sys.net[*a], &sys.net[*b]);
        // Default route first whatever the traffic: it is the one a person
        // means by "the network", and a busy VPN must not push it down the rail.
        y.default_route
            .cmp(&x.default_route)
            .then_with(|| (y.rx_bps + y.tx_bps).total_cmp(&(x.rx_bps + x.tx_bps)))
    };
    match select {
        // Honoured literally, in the order asked for, uncapped and unfiltered:
        // naming `docker0` is a decision, not a mistake to correct.
        NetSelect::Named(names) => {
            names.iter().filter_map(|want| sys.net.iter().position(|n| &n.name == want)).collect()
        }
        NetSelect::Mode(NetMode::All) => {
            // "Every link" means every link that is *doing* something, plus the
            // way out whether it is busy or not. A tunnel that has been silent
            // for the whole window is three rows saying nothing — the same
            // complaint the dead band answers one row further down, and a real
            // capture of this machine spent six rows on two idle ones.
            //
            // Judged over the retained history rather than the last sample, so a
            // row does not blink out during a lull and back on the next packet.
            // It takes the whole window of silence — about two and a half
            // minutes — for a link to go.
            let alive = |n: &NetDto| {
                n.default_route
                    || n.rx_bps.max(n.tx_bps) >= NET_IDLE_BPS
                    || n.rx_hist.iter().chain(n.tx_hist.iter()).any(|&v| v >= NET_IDLE_BPS)
            };
            let mut idx: Vec<usize> =
                (0..sys.net.len()).filter(|&i| usable(&sys.net[i]) && alive(&sys.net[i])).collect();
            idx.sort_by(busiest_first);
            idx.truncate(NET_GAUGE_MAX);
            idx
        }
        NetSelect::Mode(NetMode::Auto) => {
            let mut idx: Vec<usize> = (0..sys.net.len()).filter(|&i| usable(&sys.net[i])).collect();
            idx.sort_by(busiest_first);
            idx.truncate(1);
            idx
        }
    }
}

/// Mounts `DiskMode::All` will draw before it stops.
///
/// The daemon publishes up to 64 of them and a docker host reaches that, since
/// every image layer is a mount. Three is what an ordinary workstation has — a
/// root, a project disk and one more — and it is the same bargain
/// [`NET_GAUGE_MAX`] strikes: naming them explicitly overrides the cap, because
/// a list is a request rather than a discovery.
pub const DISK_GAUGE_MAX: usize = 3;

/// Which mounts are worth drawing, as indices into `sys.disks`.
///
/// Policy, and it lives here rather than in the daemon for the same reason
/// [`net_ifaces`] does: the daemon publishes every mount with what it *is*, and
/// each client decides. The default keeps [`DiskKind::Local`] only — a tmpfs is
/// RAM the RAM gauge already counts, an overlay is the image under a container
/// rather than a disk that can fill, and a network mount's capacity is a fact
/// about a machine that has a rail of its own.
pub fn disk_mounts(sys: &SysDto, select: &DiskSelect) -> Vec<usize> {
    let real = |d: &DiskDto| d.kind == DiskKind::Local;
    match select {
        // Honoured literally, in the order asked for, uncapped and unfiltered:
        // naming `/dev/shm` is a decision, not a mistake to correct.
        DiskSelect::Named(mounts) => mounts
            .iter()
            .filter_map(|want| sys.disks.iter().position(|d| &d.mount == want))
            .collect(),
        // The daemon's order is largest-first, and that is the order to cut
        // from: an installed snap is 100% full by construction, so a
        // fullest-first cut would spend the cap on squashfs before naming a
        // real disk. Taking the head of the list keeps the biggest three.
        DiskSelect::Mode(DiskMode::All) => {
            (0..sys.disks.len()).filter(|&i| real(&sys.disks[i])).take(DISK_GAUGE_MAX).collect()
        }
        // The root filesystem whatever its size: it is the one a person means
        // by "the disk", and the one whose filling stops the machine. Falling
        // back to the largest is for a container, where `/` is an overlay the
        // daemon does not call local and the alternative is drawing nothing.
        DiskSelect::Mode(DiskMode::Auto) => (0..sys.disks.len())
            .find(|&i| real(&sys.disks[i]) && sys.disks[i].mount == "/")
            .or_else(|| (0..sys.disks.len()).find(|&i| real(&sys.disks[i])))
            .into_iter()
            .collect(),
    }
}

/// What the SYSTEM section holds for this machine, in drawing order.
///
/// Disks last, below the series that move: they are the slowest thing on the
/// rail, so they are the thing the eye passes on the way somewhere else.
pub fn system_gauges(sys: &SysDto, net: &NetSelect, disks: &DiskSelect) -> Vec<Gauge> {
    let mut g = vec![Gauge::Cpu, Gauge::Ram];
    g.extend((0..sys.gpus.len()).map(Gauge::Gpu));
    g.extend(net_ifaces(sys, net).into_iter().map(Gauge::Net));
    g.extend(disk_mounts(sys, disks).into_iter().map(Gauge::Disk));
    g
}

/// The one reading that answers "is this machine in trouble".
///
/// **Not the CPU.** A box at 30% CPU with a full root filesystem is in trouble
/// and its CPU number says it is fine, so this is the *worst* of the things a
/// machine can be short of — and it carries which one it was, because "97%"
/// without a name is a number you have to go and investigate.
///
/// The headline of a machine's block in COMPUTE, above the block's own row per
/// reading. The SYSTEM rail still draws every gauge with its history, and that
/// is the right division: the rail describes the one machine you are working
/// on, and this column exists to choose between four.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pressure {
    /// The SYSTEM rail's own label for whatever won — `CPU`, `RAM`, `GPU`,
    /// `DSK`. Three cells every time, so the reading beside it lands in one
    /// column down the whole list rather than shifting per row.
    pub label: &'static str,
    pub pct: f32,
}

/// A used/total pair as a percentage, with a zero total reading as zero rather
/// than as a division by it. A machine that reports no RAM has not run out.
fn pct_of(used: f32, total: f32) -> f32 {
    if total > 0.0 {
        used / total * 100.0
    } else {
        0.0
    }
}

/// How full a filesystem has to be before it outranks everything a machine is
/// actually *doing*. See [`MachineRead::pressure`].
///
/// Well above [`load_role`]'s 85% danger line, and that gap is the entire fix:
/// a disk that has been 88% full for a year is a fact about the machine, not an
/// event, and the band from 85 to 95 is exactly where a well-used media drive
/// lives permanently. Ninety was tried first and is the number the reported
/// machine sat at, so it would have shipped the same red row it was meant to
/// clear.
///
/// Ninety-five is also where the number stops being arbitrary: ext4 reserves 5%
/// of a filesystem for root by default, so 95% used is where ordinary writes
/// start failing rather than where they are merely getting close.
const DISK_ALARM_PCT: f32 = 95.0;

/// One filesystem, as the compute column reads it.
#[derive(Debug, Clone, Copy)]
pub struct DiskRead {
    /// Index into `sys.disks`, so a row can name the mount and print its
    /// capacity without walking the configured selection a second time.
    pub idx: usize,
    pub pct: f32,
    /// Whether the daemon's last sweep missed this mount. Carried rather than
    /// resolved here, because the two readers want opposite things of it: the
    /// `DSK` row still prints the number it last saw, faint, and
    /// [`MachineRead::pressure`] must not raise an alarm on it at all.
    pub stale: bool,
}

/// The readings COMPUTE takes off one machine, taken once.
///
/// The headline and the block under it are answers about the same numbers, and
/// both used to go and take them again — [`machine_pressure`] was called twice
/// inside a single row, so the meter and the value drawn beside it were two
/// separate walks of the disk table. Reading once and passing the result down
/// is also what lets the headline and the `DSK` row agree on *which* mount they
/// are talking about, which under `disks = "all"` is not a given.
#[derive(Debug, Clone, Copy)]
pub struct MachineRead {
    pub cpu: f32,
    pub ram: f32,
    /// `None` on a machine with no GPU, which is not the same fact as a GPU
    /// sitting at 0% — one has nothing to say and the other is saying it.
    pub gpu: Option<f32>,
    /// The fullest of the mounts [`disk_mounts`] selected, if it selected any.
    pub disk: Option<DiskRead>,
}

/// Take a machine's readings.
///
/// Disks are filtered through [`disk_mounts`], not read raw: which mounts count
/// is a configured choice, and a machine whose rail deliberately shows only `/`
/// must not be reported as full because of a snap loopback the user already
/// said they did not care about. The *fullest* of the selected mounts wins,
/// because it is the one that stops the machine first — but a live mount beats
/// every stale one before fullness is even asked about, and only then do the
/// live ones compete on how full they are.
///
/// That ordering is the whole of the fix for a `disks = "all"` machine with a
/// hung NFS export on it. Taking the plain maximum handed the winner to a mount
/// [`MachineRead::pressure`] then had to throw away for being stale, and there
/// was nothing behind it: `/mnt/nas` stale at 99% next to a root filesystem
/// genuinely at 97% reported `CPU 12%`, which is the exact emergency the disk
/// rule exists to catch, vetoed by the one mount that had no news. Ranking
/// staleness first means the alarm sees the fullest mount that is actually
/// saying something — which is what the TypeScript port does by filtering
/// before its reduce, and the two halves of one rule have to agree.
///
/// A machine whose mounts are *all* stale still reports its last reading here,
/// because this is also what the block's `DSK` row is drawn from and the alarm
/// and the display are different questions. `pressure` keeps its own stale
/// guard for that case; the row draws the number faint, the way `draw_system`
/// has always drawn a mount nobody has heard from.
///
/// A GPU contributes the worse of its utilisation and its memory. Both are ways
/// for it to be unavailable to the next agent you start.
pub fn machine_read(sys: &SysDto, disks: &DiskSelect) -> MachineRead {
    let gpu = sys
        .gpus
        .iter()
        .map(|g| g.pct.max(pct_of(g.mem_used_gb, g.mem_total_gb)))
        .fold(f32::NEG_INFINITY, f32::max);
    let disk = disk_mounts(sys, disks)
        .into_iter()
        .filter_map(|idx| {
            let d = sys.disks.get(idx)?;
            Some(DiskRead { idx, pct: pct_of(d.used_gb, d.total_gb), stale: d.stale })
        })
        .max_by(|a, b| b.stale.cmp(&a.stale).then(a.pct.total_cmp(&b.pct)));
    MachineRead {
        cpu: sys.cpu_pct,
        ram: pct_of(sys.ram_used_gb, sys.ram_total_gb),
        gpu: (!sys.gpus.is_empty()).then_some(gpu),
        disk,
    }
}

impl MachineRead {
    /// The worst-off resource on a machine, named.
    ///
    /// **Rates first; fullness only once it is an emergency.** CPU, RAM and GPU
    /// are *rates* — what the machine is doing this second, and numbers that
    /// come back down on their own. Disk fullness is a *level*: the same number
    /// all day, moved by nobody but you. Taking the plain maximum of the four
    /// let the level win permanently. The shipping default watches the three
    /// largest local filesystems, so one 90%-full media drive held every row of
    /// the column at `DSK 90%` in danger red while the CPUs idled, and a column
    /// whose only job is answering "which of these machines is busy" answered
    /// "the disk" forever. Reported as the compute column reading high.
    ///
    /// The original insight is kept rather than reversed — a full root
    /// filesystem *is* trouble no CPU number will tell you about — it just has
    /// to be full enough to outrank what the machine is actually doing, which
    /// is [`DISK_ALARM_PCT`]. Below that the level is not hidden: the block's
    /// own `DSK` row draws it unconditionally, with its mount. It is merely no
    /// longer shouted.
    ///
    /// A stale mount is out of it entirely. A filesystem nobody has heard from
    /// is not news about how full it is, and a hung NFS export reporting 99%
    /// from an hour ago must not paint a working machine as an emergency —
    /// the judgement `draw_system` already makes when it draws a stale disk
    /// faint instead of in the colour its number earned.
    ///
    /// Ties go to whichever comes first in CPU, RAM, GPU order — a strict `>`,
    /// so a machine sitting at exactly 40% everywhere reports its CPU every tick
    /// instead of flickering between labels that are all equally true.
    pub fn pressure(&self) -> Pressure {
        let mut worst = Pressure { label: "CPU", pct: self.cpu };
        for (label, pct) in [("RAM", self.ram), ("GPU", self.gpu.unwrap_or(f32::NEG_INFINITY))] {
            if pct > worst.pct {
                worst = Pressure { label, pct };
            }
        }
        match self.disk {
            Some(d) if !d.stale && d.pct >= DISK_ALARM_PCT && d.pct > worst.pct => {
                Pressure { label: "DSK", pct: d.pct }
            }
            _ => worst,
        }
    }
}

/// The worst-off resource on a machine. See [`MachineRead::pressure`], which is
/// where the rule lives; this is the one-shot form for a caller that wants the
/// headline and nothing else.
pub fn machine_pressure(sys: &SysDto, disks: &DiskSelect) -> Pressure {
    machine_read(sys, disks).pressure()
}

/// Rows one gauge takes. Not a constant any more: the network gauge draws a
/// trace per direction, so it is a row taller than the rest.
pub const fn gauge_height(g: Gauge) -> u16 {
    match g {
        Gauge::Net(_) => NET_GAUGE_H,
        Gauge::Disk(_) => DISK_GAUGE_H,
        _ => GAUGE_H,
    }
}

/// Rows a set of gauges needs.
pub fn system_rows_used(gauges: &[Gauge]) -> u16 {
    gauges.iter().copied().map(gauge_height).sum()
}

/// The height the SYSTEM section asks the layout for, separator included.
///
/// Taken from the gauge list rather than its length, so a machine whose rail
/// holds a network gauge is measured with that gauge's real height. Both the
/// drawing and the hit testing go through this same list.
pub fn system_h_wanted(gauges: &[Gauge]) -> u16 {
    system_h_for_gauge_rows(gauges.iter().copied().map(gauge_height).sum())
}

/// What the CPU row says it is: the model, and the thread count when there is
/// still room for it.
///
/// The count is appended rather than always shown because `Ryzen 7 5700 16T` is
/// sixteen cells and the default rail has fourteen — so the wide-rail user gets
/// both and the default-rail user gets the name, rather than everyone getting a
/// name cut off mid-word. `gauge_head` does the cutting; this only decides what
/// is worth offering it.
fn cpu_ident(sys: &SysDto) -> String {
    let Some(model) = sys.cpu_model.as_deref().filter(|m| !m.is_empty()) else {
        return String::new();
    };
    match sys.cpu_threads {
        Some(t) => format!("{model} {t}T"),
        None => model.to_string(),
    }
}

/// A used/total pair of capacities in nine cells or fewer.
///
/// One unit for the pair, taken from the total, so the two numbers stay
/// comparable at a glance the way RAM's `19/32G` is. Terabytes above a
/// terabyte, because `3564/3667G` is ten cells of a twenty-six-cell rail spent
/// on four digits nobody reads and `3.5/3.6T` says the same thing in eight.
///
/// **Binary, not decimal.** `SysDto`'s `*_gb` are GiB — `vfs_gb` divides by
/// 1024³ — so a `T` here has to be 1024 of them or the rail prints 3.7 where
/// `df -h` prints 3.6, and `df` is exactly what someone reaches for to check.
fn cap_pair(used_gb: f32, total_gb: f32) -> String {
    const TIB: f32 = 1024.0;
    if total_gb >= TIB {
        format!("{:.1}/{:.1}T", used_gb / TIB, total_gb / TIB)
    } else {
        format!("{used_gb:.0}/{total_gb:.0}G")
    }
}

/// Bytes per second in four cells or fewer.
fn fmt_rate(bps: f32) -> String {
    match bps {
        b if b >= 1e9 => format!("{:.1}G", b / 1e9),
        b if b >= 10e6 => format!("{:.0}M", b / 1e6),
        b if b >= 1e6 => format!("{:.1}M", b / 1e6),
        b if b >= 1e3 => format!("{:.0}k", b / 1e3),
        b => format!("{b:.0}B"),
    }
}

/// A gauge's first row: what it is on the left, what it *is* in the middle,
/// where it stands on the right.
///
/// The middle slot is the hardware's name — `Ryzen 7 5700`, `RTX 4070`,
/// `enp1s0` — and it is the first thing dropped when the rail is too narrow to
/// hold all three. It has to be: the label says which gauge this is and the
/// value is the reading, so an identity that pushed either off the row would
/// have cost more than it told you. At the default 28-cell rail there are
/// fourteen cells for it beside CPU's `34% 61°`.
struct Head<'a> {
    /// Which gauge this is: `CPU`, `RAM`, `GPU0`, `DSK`.
    label: &'a str,
    /// What the hardware is. Empty when there is nothing to say, or nothing
    /// worth the cells.
    ident: &'a str,
    /// How to cut `ident` when it does not fit.
    fit: Fit,
    /// The reading.
    value: &'a str,
    color: Color,
}

/// How an identity is shortened when the rail is narrower than it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// Whole words, or nothing at all. See [`fit_words`].
    Words,
    /// Keep the end. See [`fit_path`].
    Path,
}

/// The longest whole-word prefix of `ident` that fits in `room` cells.
///
/// Whole words, because cutting mid-token is what turns `Ryzen 7 5700 16T` into
/// `Ryzen 7 5700 1` — a number that is not a fact about anything. Dropping the
/// thread count is a smaller loss than printing a wrong one, and a rail wide
/// enough gets both. Nothing fits at all means nothing is drawn, rather than a
/// fragment of the first word.
fn fit_words(ident: &str, room: u16) -> &str {
    let room = room as usize;
    if ident.chars().count() <= room {
        return ident;
    }
    let mut end = 0;
    for (i, _) in ident.match_indices(' ') {
        if ident[..i].chars().count() > room {
            break;
        }
        end = i;
    }
    &ident[..end]
}

/// The tail of `path` in `room` cells, with `…` standing for what was cut.
///
/// Cut from the *left*, which is the opposite of [`fit_words`] and for a reason:
/// a mount point's last segment is the half that identifies it. `/media/fast`
/// and `/media/archive` agree on everything before it, so a right-hand cut would
/// draw the same string for both — the exact failure the words rule avoids by
/// drawing nothing. Whole segments where they fit, so what is left is still a
/// path rather than a fragment of one.
fn fit_path(path: &str, room: u16) -> String {
    let (room, len) = (room as usize, path.chars().count());
    if len <= room {
        return path.to_string();
    }
    if room == 0 {
        return String::new();
    }
    // Whole segments from the right, as many as fit under the ellipsis.
    let mut best = String::new();
    for (i, _) in path.rmatch_indices('/') {
        let cand = format!("…{}", &path[i..]);
        if cand.chars().count() > room {
            break;
        }
        best = cand;
    }
    if !best.is_empty() {
        return best;
    }
    // Not even the last segment fits. Its end is still the part that differs
    // between two mounts under one parent, so that is what survives.
    let tail: String = path.chars().skip(len - (room - 1)).collect();
    format!("…{tail}")
}

fn gauge_head(buf: &mut Buffer, area: LRect, y: u16, h: Head<'_>, theme: &Theme) {
    let Head { label, ident, fit, value, color } = h;
    let bound = area.x + area.width;
    put_str(buf, area.x, y, label, bound, Pen::new(theme.muted, theme.ground));
    if !ident.is_empty() {
        // One space after the label, one before the value: without the second
        // the two run together on a rail that fits the name exactly.
        let x = area.x + label.chars().count() as u16 + 1;
        let room = bound.saturating_sub(x).saturating_sub(value.chars().count() as u16 + 1);
        let cut = match fit {
            Fit::Words => fit_words(ident, room).to_string(),
            Fit::Path => fit_path(ident, room),
        };
        put_str(buf, x, y, &cut, bound, Pen::new(theme.faint, theme.ground));
    }
    let vx = bound.saturating_sub(value.chars().count() as u16);
    put_str(buf, vx, y, value, bound, Pen::new(color, theme.ground));
}

/// A gauge's second row: its trace, across every cell the rail has.
///
/// Drawn on `surface` rather than the ground, which gives the trace a plot area
/// to sit in — without it the braille reads as loose dots rather than a figure,
/// and the empty rows above the line belong to nothing.
fn gauge_trace(buf: &mut Buffer, area: LRect, y: u16, glyphs: &str, color: Color, theme: &Theme) {
    let bound = area.x + area.width;
    fill_row(buf, area.x, y, bound, theme.surface);
    put_str(buf, area.x, y, glyphs, bound, Pen::new(color, theme.surface));
}

/// Draws the gauges, and returns how many rows it actually used.
///
/// The count is returned rather than recomputed because BOOTH stacks a block per
/// machine and has to know where the next one starts: asking the renderer is the
/// only version of that arithmetic which cannot disagree with what was drawn.
/// `gauges` is passed in rather than recomputed from `sys`, because which
/// interfaces appear is a configured choice and the drawing is not the place
/// that reads configuration. The rail hands over the same `view.gauges` the
/// layout was sized with and hit testing resolves against, so all three agree by
/// construction instead of by three copies of one filter.
fn draw_system(
    buf: &mut Buffer,
    area: LRect,
    sys: &SysDto,
    gauges: &[Gauge],
    theme: &Theme,
) -> u16 {
    let bottom = area.y + area.height;
    let cells = area.width as usize;
    let multi_gpu = sys.gpus.len() > 1;
    let multi_net = gauges.iter().filter(|g| matches!(g, Gauge::Net(_))).count() > 1;
    let mut y = area.y;

    for &gauge in gauges {
        // All of a gauge's rows or none: a label stranded above the fold
        // without its trace reads as a half-drawn screen rather than a short
        // one. This is also what makes the section clip cleanly when a
        // configured height is smaller than the machine needs.
        let gauge_h = gauge_height(gauge);
        if y + gauge_h > bottom {
            break;
        }
        match gauge {
            Gauge::Cpu => {
                let temp = sys.cpu_temp.map(|t| format!(" {t:.0}°")).unwrap_or_default();
                let color = theme.role(load_role(sys.cpu_pct));
                let head = Head {
                    label: "CPU",
                    ident: &cpu_ident(sys),
                    fit: Fit::Words,
                    value: &format!("{:.0}%{temp}", sys.cpu_pct),
                    color,
                };
                gauge_head(buf, area, y, head, theme);
                gauge_trace(buf, area, y + 1, &braille_trace(&sys.cpu_hist, cells), color, theme);
            }
            Gauge::Ram => {
                let pct = if sys.ram_total_gb > 0.0 {
                    sys.ram_used_gb / sys.ram_total_gb * 100.0
                } else {
                    0.0
                };
                let color = theme.role(load_role(pct));
                let value = format!("{:.0}/{:.0}G", sys.ram_used_gb, sys.ram_total_gb);
                // Swap only once some is in use. A machine that has swap and is
                // not touching it has nothing to say here, and "swap 0/8G" on
                // every rail forever would be noise rather than a reading.
                let ident = if sys.swap_used_gb >= 0.05 {
                    format!("swap {:.0}/{:.0}G", sys.swap_used_gb, sys.swap_total_gb)
                } else {
                    String::new()
                };
                gauge_head(
                    buf,
                    area,
                    y,
                    Head { label: "RAM", ident: &ident, fit: Fit::Words, value: &value, color },
                    theme,
                );
                gauge_trace(buf, area, y + 1, &braille_trace(&sys.ram_hist, cells), color, theme);
            }
            Gauge::Gpu(i) => {
                let Some(gpu) = sys.gpus.get(i) else { continue };
                let color = theme.role(load_role(gpu.pct));
                // Numbered only when there is more than one, so the ordinary
                // single-GPU machine is not made to look like a rack.
                let label = if multi_gpu { format!("GPU{i}") } else { "GPU".to_string() };
                let value =
                    format!("{:.0}% {:.0}/{:.0}G", gpu.pct, gpu.mem_used_gb, gpu.mem_total_gb);
                gauge_head(
                    buf,
                    area,
                    y,
                    Head { label: &label, ident: &gpu.name, fit: Fit::Words, value: &value, color },
                    theme,
                );
                gauge_trace(buf, area, y + 1, &braille_trace(&gpu.hist, cells), color, theme);
            }
            Gauge::Net(i) => {
                let Some(n) = sys.net.get(i) else { continue };
                // Named only when the rail holds more than one, so the ordinary
                // single-link machine is not made to look like a router.
                let label = if multi_net { n.name.as_str() } else { "" };
                draw_net_gauge(buf, area, y, n, label, cells, theme);
            }
            Gauge::Disk(i) => {
                let Some(d) = sys.disks.get(i) else { continue };
                let pct = if d.total_gb > 0.0 { d.used_gb / d.total_gb * 100.0 } else { 0.0 };
                // A stale mount keeps its last reading and is drawn faint
                // rather than in the colour that reading earned. A filesystem
                // nobody has heard from is not an alarm about how full it is —
                // it is the older news that the answer is out of date, and a
                // red row would say the first thing while meaning the second.
                let color = if d.stale { theme.faint } else { theme.role(load_role(pct)) };
                // The mount is the identity here, and unlike every other
                // gauge's it is never decoration: two disks with their mounts
                // dropped are two identical rows. That is why it is cut rather
                // than abandoned — see [`fit_path`].
                let head = Head {
                    label: "DSK",
                    ident: &d.mount,
                    fit: Fit::Path,
                    value: &cap_pair(d.used_gb, d.total_gb),
                    color,
                };
                gauge_head(buf, area, y, head, theme);
            }
        }
        y += gauge_h;
    }
    y - area.y
}

/// The network gauge. Different enough from the others to be worth its own
/// function: throughput has no denominator, so there is no percentage to take a
/// [`load_role`] from and nothing to divide by for the trace.
///
/// A trace per direction rather than one mirrored around a midline. The mirror
/// fitted in two rows but left two dot rows per direction, and two dot rows is
/// one bit: everything under a quarter of the shared scale collapsed onto the
/// baseline, so a real download running under a heavier upload was drawn as the
/// same single dot an idle link drew. Splitting them costs the row that buys
/// four levels each — and lets each carry its own colour, which one glyph row
/// holding both directions could never do.
///
/// Colour means direction here rather than severity: a saturated link is the
/// machine working, never a warning. The leading arrow says the same thing
/// again, so the rows still read on a monochrome terminal and for a reader who
/// cannot separate the two hues.
fn draw_net_gauge(
    buf: &mut Buffer,
    area: LRect,
    y: u16,
    n: &NetDto,
    name: &str,
    cells: usize,
    theme: &Theme,
) {
    let bound = area.x + area.width;
    let (dn, up) = (format!("↓{}", fmt_rate(n.rx_bps)), format!("↑{}", fmt_rate(n.tx_bps)));
    put_str(buf, area.x, y, "NET", bound, Pen::new(theme.muted, theme.ground));
    // The identity slot, on the same terms as every other gauge's: the
    // interface name once there is more than one, and the negotiated link speed
    // after it when the rail is wide enough to carry both.
    if !name.is_empty() {
        let ident = match n.speed_mbps {
            Some(mbps) if mbps >= 1000 => format!("{name} {}G", mbps / 1000),
            Some(mbps) => format!("{name} {mbps}M"),
            None => name.to_string(),
        };
        let x = area.x + 4;
        let room = bound
            .saturating_sub(x)
            .saturating_sub((dn.chars().count() + up.chars().count() + 2) as u16);
        put_str(buf, x, y, fit_words(&ident, room), bound, Pen::new(theme.faint, theme.ground));
    }
    let w = (dn.chars().count() + 1 + up.chars().count()) as u16;
    let vx = bound.saturating_sub(w);
    put_str(buf, vx, y, &dn, bound, Pen::new(theme.info, theme.ground));
    put_str(
        buf,
        vx + dn.chars().count() as u16 + 1,
        y,
        &up,
        bound,
        Pen::new(theme.accent, theme.ground),
    );

    // Autoscaled to the window peak over the samples actually on screen, and
    // shared between the two directions so the pair compares like with like: a
    // flat ↓ under a full ↑ is the picture of an upload, which is a fact worth
    // keeping. Scaling each against its own peak would make both rows full and
    // throw that away.
    //
    // Below NET_IDLE_BPS a sample is passed through as an exact zero, which is
    // what `braille_traffic` draws as nothing. That floor is in bytes rather
    // than in scale units on purpose — as a fraction of the peak it would move
    // with the traffic and silence would never quite reach it.
    let shown = cells * 2;
    let peak = n
        .rx_hist
        .iter()
        .rev()
        .take(shown)
        .chain(n.tx_hist.iter().rev().take(shown))
        .fold(NET_FLOOR_BPS, |a, &b| a.max(b));
    let scale = |v: &f32| {
        if *v < NET_IDLE_BPS {
            0.0
        } else {
            (v / peak * 100.0).clamp(0.0, 100.0)
        }
    };
    let (rx, tx): (Vec<f32>, Vec<f32>) =
        (n.rx_hist.iter().map(scale).collect(), n.tx_hist.iter().map(scale).collect());
    // The arrow takes the first cell of each trace row; the rest is the plot.
    let plot = LRect::new(area.x + 1, area.y, area.width.saturating_sub(1), area.height);
    let plot_cells = plot.width as usize;
    for (row, (series, color)) in [(&rx, theme.info), (&tx, theme.accent)].iter().enumerate() {
        let ty = y + 1 + row as u16;
        let arrow = if row == 0 { "↓" } else { "↑" };
        gauge_trace(buf, area, ty, "", *color, theme);
        put_str(buf, area.x, ty, arrow, bound, Pen::new(*color, theme.surface));
        put_str(
            buf,
            plot.x,
            ty,
            &braille_traffic(series, plot_cells),
            bound,
            Pen::new(*color, theme.surface),
        );
    }
}

fn draw_stage_box(
    buf: &mut Buffer,
    geom: &Geom,
    ws: Option<&WorkspaceDetail>,
    view: &View,
    theme: &Theme,
) {
    let title = stage_title(ws, view);
    draw_box(buf, geom.stage_box, &title, theme.border(view.focus == Focus::Stage), theme.ground);
}

/// Width of the list column on the Docker page.
///
/// A share of the stage rather than a constant, so a wide terminal gives the
/// logs the room, and a narrow one still lists names. The Files page used this
/// too while it was one listing; it is the Finder trail now, and that one is
/// sized by how deep it has been walked — see [`files_cols_shown`].
fn tree_width(stage_w: u16) -> u16 {
    (stage_w / 3).clamp(TREE_MIN_W, 40).min(stage_w.saturating_sub(20))
}

/// The narrowest a list column beside a body is drawn: DOCKER's tree.
const TREE_MIN_W: u16 = 16;

/// [`tree_width`] where the pointer has chosen a width: held to the same floor,
/// and leaving the logs the twenty cells they need.
fn tree_width_with(stage_w: u16, pref: Option<u16>) -> u16 {
    match pref {
        Some(w) => w.clamp(TREE_MIN_W, stage_w.saturating_sub(20).max(TREE_MIN_W)),
        None => tree_width(stage_w),
    }
}

/// Cells one Finder column takes, its left separator included.
///
/// Twenty leaves nineteen to write in, which is a change marker, a space, about
/// fifteen characters of name and the `▸` that says a folder opens. Names are
/// clipped at that, and they have to be: the point of the trail is that four
/// directories are on screen at once, and a column wide enough for the longest
/// name in a `node_modules` would put one there.
pub const FILES_COL_W: u16 = 20;

/// Cells the open file keeps whatever the trail does.
pub const FILES_FILE_MIN_W: u16 = 24;

/// How many of the trail's columns are drawn beside a `stage_w`-wide stage.
///
/// A floor and a ceiling, and they answer different worries. The floor is the
/// file's: under it there is no room for a browser and a file at once, and this
/// page is about the file — so the browser goes to nothing rather than squeezing
/// the thing you came to read, which is what the old single column did on a
/// narrow terminal too.
///
/// The ceiling is a half share of the stage. Without it, walking six directories
/// deep on a wide terminal would leave the file whatever strip the trail had not
/// claimed, and the deeper you went the less of the file you could see — a
/// browser that eats the page it is a sidebar of.
pub fn files_cols_shown(stage_w: u16, depth: usize) -> usize {
    if stage_w < FILES_COL_W + 1 + FILES_FILE_MIN_W {
        return 0;
    }
    let room = (stage_w / 2).min(stage_w - FILES_FILE_MIN_W).saturating_sub(1);
    ((room / FILES_COL_W) as usize).clamp(1, depth.max(1))
}

/// Trail index of the leftmost drawn column.
///
/// The trail scrolls left as it grows, so the deepest column — the one you are
/// working in — is the one that stays on screen. Walking `←` back past the left
/// edge pans the other way, which is the only time the deepest column leaves.
pub fn files_first_col(depth: usize, shown: usize, col: usize) -> usize {
    let first = depth.saturating_sub(shown);
    first.min(col)
}

/// The `[find]` button on the browser's top border.
pub const FILES_FIND_LABEL: &str = "[find]";

/// Where `[find]` sits, right-aligned on the browser's border. Draw and hit
/// test both come through here, so the button cannot be painted in one place
/// and clicked in another.
pub fn files_find_span(tree_box: &LRect) -> (u16, u16) {
    let w = FILES_FIND_LABEL.len() as u16;
    let end = tree_box.right().saturating_sub(1);
    (end.saturating_sub(w), end)
}

/// The browser box on the Files and Docs pages — the outer rectangle whose
/// border carries the column names and `[find]`.
///
/// One box around the whole trail rather than a box per column: adjacent boxes
/// would put two border cells between every pair of columns, and at four columns
/// that is eight cells of rule down the middle of a listing. The separators
/// inside it are drawn by [`draw_files_page`].
pub fn files_tree_box(geom: &Geom, depth: usize) -> LRect {
    let outer = geom.stage_box;
    let n = files_cols_shown(outer.width, depth) as u16;
    let w = if n == 0 { 0 } else { n * FILES_COL_W + 1 };
    LRect::new(outer.x, outer.y, w, outer.height)
}

/// Where each drawn column's rows go, left to right.
///
/// The separators sit at `x + i * FILES_COL_W` for every `i` from the left
/// border to the right one, so every column is the same width — including the
/// last, which is what stops the trail from having a runt on the end.
pub fn files_columns(geom: &Geom, depth: usize) -> Vec<LRect> {
    let outer = files_tree_box(geom, depth);
    if outer.width == 0 || outer.height < 2 {
        return Vec::new();
    }
    let n = files_cols_shown(geom.stage_box.width, depth);
    (0..n)
        .map(|i| {
            LRect::new(
                outer.x + i as u16 * FILES_COL_W + 1,
                outer.y + 1,
                FILES_COL_W - 1,
                outer.height.saturating_sub(2),
            )
        })
        .collect()
}

/// The drawn column `x` is over, if any.
///
/// Shared by the hit test and by a drag's clip, so a press cannot select in one
/// column and copy out of another.
pub fn files_col_at(geom: &Geom, depth: usize, x: u16) -> Option<(usize, LRect)> {
    files_columns(geom, depth).into_iter().enumerate().find(|(_, r)| x >= r.x && x < r.right())
}

/// The interior of the box the open file is drawn in — the other column of the
/// Files and Docs pages, on the same terms as [`docker_logs_inner`].
///
/// The hint row at the bottom is left in: it is a row of the same box, and a
/// selection that stopped one row short of what is drawn is a clip you can see.
pub fn files_body_inner(geom: &Geom, depth: usize) -> LRect {
    let outer = geom.stage_box;
    let tree_w = files_tree_box(geom, depth).width;
    LRect::new(
        outer.x + tree_w + 1,
        outer.y + 1,
        outer.width.saturating_sub(tree_w + 2),
        outer.height.saturating_sub(2),
    )
}

/// The Docker page's list column, on the same terms.
pub fn docker_row_area(geom: &Geom, pref: Option<u16>) -> LRect {
    let outer = geom.stage_box;
    let w = tree_width_with(outer.width, pref);
    LRect::new(outer.x + 1, outer.y + 1, w.saturating_sub(2), outer.height.saturating_sub(2))
}

/// The first row of a list that is on screen, given where the cursor is.
///
/// Scrolls only far enough to keep the cursor visible, which is what both pages
/// do — a directory outgrows its column long before the terminal runs out of
/// rows, and a list that recentres on every keypress is hard to read.
///
/// That "only far enough" is the deliberate difference from the daemon's old
/// `Workspace::proc_scroll`, which centred the selection. Both kept the cursor
/// on screen; this one also keeps the rows around it still.
pub fn first_visible(sel: usize, height: u16) -> usize {
    sel.saturating_sub((height as usize).saturating_sub(1))
}

/// The same, for the three rail lists, with the cursor clamped into the list
/// first.
///
/// The rails change under their own cursor in a way the pages do not: an agent
/// exits, a process is killed, a file is staged away — and nothing walks the
/// cursor back, so it can name a row that is no longer there. [`first_visible`]
/// alone would then scroll the list off its own bottom and leave blank rows
/// under the last one. Clamping costs the length, which is why this is separate
/// rather than folded into `first_visible`: the pages pass a cursor that is
/// always in range.
///
/// Both the drawing and [`crate::hit::at`] go through it. A rail that scrolled
/// by one rule and hit-tested by another would select a different row than the
/// one under the pointer, which is the bug the GIT page's own note warns about.
pub fn rail_first(sel: usize, len: usize, height: u16) -> usize {
    first_visible(sel.min(len.saturating_sub(1)), height)
}

/// The name a trail column wears on the border above it.
///
/// The workspace root has no basename, so it is `/` — except on DOCS, where the
/// root of the trail *is* the docs listing and saying so is the one thing that
/// tells the two pages apart at a glance.
fn column_label(page: Page, dir: &str, root: bool) -> String {
    if dir.is_empty() {
        return if page == Page::Docs { " docs ".into() } else { " / ".into() };
    }
    let base = dir.rsplit('/').next().unwrap_or(dir);
    if root {
        format!(" {dir} ")
    } else {
        format!(" {base} ")
    }
}

/// The Files page: a Finder-style trail of directories beside the file it opens.
fn draw_files_page(
    buf: &mut Buffer,
    geom: &Geom,
    page: Page,
    files: Option<&Files>,
    view: &View,
    theme: &Theme,
) {
    let outer = geom.stage_box;
    let empty = if page == Page::Docs { " DOCS " } else { " FILES " };
    let Some(files) = files else {
        draw_box(buf, outer, empty, theme.rule, theme.ground);
        return;
    };

    let depth = files.depth();
    let tree_box = files_tree_box(geom, depth);
    let columns = files_columns(geom, depth);
    let shown = columns.len();
    let first = files_first_col(depth, shown, files.col);
    let view_box = LRect::new(
        outer.x + tree_box.width,
        outer.y,
        outer.width.saturating_sub(tree_box.width),
        outer.height,
    );
    // The browser has the keyboard whenever the file does not. Its cursor stays
    // drawn either way — a trail with no row marked is a path with no position
    // on it — but dimmed, so which of the two columns `j`/`k` is about to move
    // is something you can see rather than something you remember.
    let browsing = view.focus != Focus::Stage;

    if tree_box.width > 0 {
        draw_box(buf, tree_box, "", theme.border(browsing), theme.ground);
        let (find_x, _) = files_find_span(&tree_box);
        // The separators between columns, and each column's name over it. Drawn
        // after the box so the `┬`/`┴` land on top of its border row.
        for (i, rows) in columns.iter().enumerate() {
            let sep = rows.x - 1;
            if i > 0 {
                for y in tree_box.y..tree_box.bottom() {
                    put_str(
                        buf,
                        sep,
                        y,
                        "│",
                        sep + 1,
                        Pen::new(theme.border(browsing), theme.ground),
                    );
                }
                put_str(
                    buf,
                    sep,
                    tree_box.y,
                    "┬",
                    sep + 1,
                    Pen::new(theme.border(browsing), theme.ground),
                );
                let bottom = tree_box.bottom().saturating_sub(1);
                put_str(
                    buf,
                    sep,
                    bottom,
                    "┴",
                    sep + 1,
                    Pen::new(theme.border(browsing), theme.ground),
                );
            }
            let trail = first + i;
            let Some(column) = files.cols.get(trail) else { continue };
            let here = trail == files.col;
            let label = column_label(page, &column.dir, trail == 0 && !column.dir.is_empty());
            // The last drawn column shares its border with `[find]`, so its name
            // stops before the button rather than running under it.
            let room = if i + 1 == shown {
                find_x.saturating_sub(rows.x) as usize
            } else {
                rows.width as usize
            };
            let fg = if here && browsing { theme.ink } else { theme.faint };
            put_str(
                buf,
                rows.x,
                tree_box.y,
                &ellipsize(&label, room),
                tree_box.right(),
                Pen::new(fg, theme.ground),
            );
        }
        // `[find]` on the browser's own border, where the daemon drew it: the
        // search is about the files in front of you, so its button belongs on
        // them rather than on a footer at the other end of the screen.
        put_str(
            buf,
            find_x,
            tree_box.y,
            FILES_FIND_LABEL,
            tree_box.right(),
            Pen::new(theme.faint, theme.ground),
        );
    }

    for (i, rows) in columns.iter().enumerate() {
        let Some(column) = files.cols.get(first + i) else { continue };
        let here = first + i == files.col;
        let bound = rows.x + rows.width;
        let visible = rows.height as usize;
        let start = first_visible(column.sel, rows.height);
        for (n, e) in column.entries.iter().skip(start).take(visible).enumerate() {
            let y = rows.y + n as u16;
            let cursor = start + n == column.sel;
            // Three states, not two. The column with the keyboard marks its row
            // the way every list in this workbench does; the columns behind it
            // mark the row you came *through*, which is what makes the trail a
            // path rather than four directories that happen to be adjacent.
            let bg = match (cursor, here && browsing) {
                (false, _) => theme.ground,
                (true, true) => theme.selection,
                (true, false) => theme.surface,
            };
            for x in rows.x..bound {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(" ");
                    cell.set_bg(bg);
                }
            }
            // `●` for a change and `▸` for a folder, both single-cell: the rail
            // rules apply here too. The chevron replaces the trailing `/` the
            // single listing used — it says the same thing in the same cell, and
            // it says it on the edge the next column opens from.
            let marker = if e.changed { "●" } else { " " };
            let fg = if e.is_dir { theme.accent } else { theme.ink };
            put_str(buf, rows.x, y, marker, bound, Pen::new(theme.attention, bg));
            let room = rows.width.saturating_sub(if e.is_dir { 3 } else { 2 });
            let text = ellipsize(&e.name, room as usize);
            put_str(buf, rows.x + 2, y, &text, bound, Pen::new(fg, bg));
            if e.is_dir {
                put_str(buf, bound - 1, y, "▸", bound, Pen::new(theme.faint, bg));
            }
        }
    }

    let title = match &files.open {
        // The asterisk is the whole unsaved-changes signal, so it goes where
        // the eye already is rather than into a status line further away.
        Some(f) if f.dirty => format!(" {} * ", f.path),
        Some(f) => format!(" {} ", f.path),
        None => " (no file) ".to_string(),
    };
    let editing = files.open.as_ref().is_some_and(|f| f.mode == EditMode::Edit);
    let focused = editing || view.focus == Focus::Stage;
    draw_box(buf, view_box, &title, theme.border(focused), theme.ground);
    let Some(open) = &files.open else { return };
    let inner = LRect::new(
        view_box.x + 1,
        view_box.y + 1,
        view_box.width.saturating_sub(2),
        view_box.height.saturating_sub(2),
    );
    // One row at the bottom for the notice and the keys, as the diff page does.
    let body = LRect::new(inner.x, inner.y, inner.width, inner.height.saturating_sub(1));
    // The minimap comes off the right of the file column, and takes all of its
    // width or none — see `minimap::width`.
    let map_w = minimap::width(body.width);
    let text = LRect::new(body.x, body.y, body.width - map_w, body.height);
    draw_editor_body(buf, text, open, theme);
    if map_w > 0 {
        // While editing, the widget owns the scrolling and this side cannot ask
        // it where it is; the cursor is the one anchor both agree on.
        let top = match open.mode {
            EditMode::Edit => open.area.cursor().0.saturating_sub(text.height as usize / 2),
            EditMode::View => open.scroll,
        };
        minimap::draw(
            buf,
            LRect::new(text.right(), body.y, map_w, body.height),
            open,
            text.height,
            top,
            theme,
        );
    }

    if inner.height > 0 {
        let bound = inner.x + inner.width;
        let y = inner.y + inner.height - 1;
        // On this page `j`/`k` walk the trail until the cursor is moved onto the
        // file, so the hint says which of the two it is about to do — and while
        // it is the trail, it says what else the trail answers to.
        let scroll =
            if view.focus == Focus::Stage { "j/k scroll" } else { "←/→ walk   space peek" };
        let hints = match (open.mode, open.editable()) {
            (_, false) => format!("read-only   {scroll}   q close"),
            (EditMode::View, _) => format!("e edit   {scroll}   q close"),
            (EditMode::Edit, _) => "C-s save   esc stop editing".to_string(),
        };
        let (text, fg) = match (&open.notice, open.truncated) {
            (Some(n), _) => (n.clone(), theme.attention),
            (None, true) => ("… truncated; download to see the rest".to_string(), theme.attention),
            (None, false) => (hints, theme.faint),
        };
        for x in inner.x..bound {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_bg(theme.ground);
            }
        }
        put_str(
            buf,
            inner.x,
            y,
            &ellipsize(&text, inner.width as usize),
            bound,
            Pen::new(fg, theme.ground),
        );
    }
}

/// How wide the line numbers are, before the space after them.
///
/// Wide enough for the last line's number, so the gutter does not shift under
/// the reader as they scroll into four digits.
fn editor_gutter_digits(open: &Editor) -> usize {
    open.lines().len().max(1).to_string().len().max(3)
}

/// Width of the line-number gutter down the left of a file being read, in cells.
///
/// Public because a copy has to skip it. The gutter is chrome drawn *inside* the
/// text column, so a selection clipped to the column took the line numbers with
/// it and pasted code that no longer compiles — reported exactly that way. Zero
/// while editing: the widget draws its own body with no gutter at all.
///
/// The same function the drawing uses, so the number cannot be right in one
/// place and stale in the other.
pub fn editor_gutter_w(open: &Editor) -> u16 {
    if open.mode == EditMode::Edit {
        return 0;
    }
    editor_gutter_digits(open) as u16 + 1
}

/// The diff's marker column: `#` on a picked line, `>` on the cursor, `|` on the
/// cursor's hunk. One cell, and skipped by a copy for the same reason the
/// editor's line numbers are — it is chrome, not diff.
pub const DIFF_GUTTER_W: u16 = 1;

/// Cells of code the line-number columns must leave behind, or they are not
/// drawn at all.
///
/// The same bargain [`GIT_GRAPH_MIN_W`] strikes for the commit graph: numbers
/// are an orientation aid *over* the text, so a gutter that leaves twenty cells
/// of code has taken more than it gave. The GIT page's body is the narrow case
/// — it is what is left after the refs column — and it is the one that made the
/// floor necessary.
pub const DIFF_TEXT_MIN_W: u16 = 32;

/// The editor's text: highlighted rows while reading, the live widget while
/// editing.
///
/// Two renderers because they answer different questions. Reading wants colour
/// and a line-number gutter; editing wants a cursor that is *actually* the
/// buffer's cursor, with the widget's own scrolling — and reimplementing that
/// on top of a highlighted view is how a cursor ends up one row off its text.
fn draw_editor_body(buf: &mut Buffer, area: LRect, open: &Editor, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if open.mode == EditMode::Edit {
        let rect = to_rect(area);
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(" ");
                    cell.set_bg(theme.ground);
                }
            }
        }
        open.area.render(rect, buf);
        return;
    }

    let bound = area.x + area.width;
    let digits = editor_gutter_digits(open);
    let gutter_w = editor_gutter_w(open);
    for (i, runs) in
        open.highlighted.iter().skip(open.scroll).take(area.height as usize).enumerate()
    {
        let y = area.y + i as u16;
        for x in area.x..bound {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_bg(theme.ground);
            }
        }
        let n = open.scroll + i + 1;
        put_str(
            buf,
            area.x,
            y,
            &format!("{n:>width$} ", width = digits),
            bound,
            Pen::new(theme.faint, theme.ground),
        );
        let mut x = area.x + gutter_w;
        for (token, text) in runs {
            if x >= bound {
                break;
            }
            let fg = match token {
                Token::Plain => theme.ink,
                Token::Comment => theme.muted,
                Token::Str => theme.ok,
                Token::Number => theme.accent,
                Token::Keyword => theme.attention,
                Token::Type => theme.info,
            };
            // Tabs would advance the cursor by more than the cell they occupy,
            // which puts every run after them in the wrong column.
            let text = text.replace('\t', "    ");
            let text = ellipsize(&text, bound.saturating_sub(x) as usize);
            put_str(buf, x, y, &text, bound, Pen::new(fg, theme.ground));
            x += text.chars().count() as u16;
        }
    }
}

/// Fill a row with the cursor background and return the pen to write it in.
///
/// Every list on this page does the same three lines before writing anything;
/// doing it once means a row cannot be highlighted in one branch and left
/// transparent in another.
fn row_ground(buf: &mut Buffer, area: LRect, y: u16, cursor: bool, theme: &Theme) -> Color {
    let bg = theme.row_bg(cursor);
    for x in area.x..area.x + area.width {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(" ");
            cell.set_bg(bg);
        }
    }
    bg
}

/// `↑2 ↓1`, or nothing when a branch is level with its upstream.
fn drift(entry: &BranchDto) -> String {
    match (entry.ahead, entry.behind) {
        (0, 0) => String::new(),
        (a, 0) => format!("↑{a}"),
        (0, b) => format!("↓{b}"),
        (a, b) => format!("↑{a}↓{b}"),
    }
}

/// The GIT page: the repository's refs over its history, beside a diff.
///
/// Two cursors, as the Docker page has two: REFS chooses what the history is
/// *about*, HISTORY chooses what the body shows. Neither moves anything in the
/// repository — see [`Page::Git`].
fn draw_git_page(
    buf: &mut Buffer,
    geom: &Geom,
    ws: Option<&WorkspaceDetail>,
    git: Option<&Git>,
    view: &View,
    theme: &Theme,
) {
    let cols = git_columns(geom.stage_box, view.git_w);
    let changes = ws.and_then(|w| w.changes.as_ref());
    let here = ws.map(|w| w.id);
    let empty = Git::default();
    let git = git.unwrap_or(&empty);

    draw_git_refs(buf, &cols, git, changes, here, view, theme);
    draw_git_history(buf, &cols, git, view, theme);

    // The body is the diff widget the DIFF page uses, in another box. A commit
    // is history, so nothing in it can be staged and its hint row says so on
    // its own — `DiffKind::Commit` already carries that.
    match &git.body {
        Some(diff) => {
            draw_diff_in(buf, cols.body_box, Some(diff), view.focus == Focus::Stage, theme)
        }
        None => {
            draw_box(buf, cols.body_box, " COMMIT ", theme.rule, theme.ground);
            if cols.body_box.width > 4 && cols.body_box.height > 2 {
                let msg = if git.loaded {
                    "Enter on a commit to read it"
                } else if ws.is_none() {
                    "no workspace open"
                } else {
                    "loading…"
                };
                put_str(
                    buf,
                    cols.body_box.x + 2,
                    cols.body_box.y + 1,
                    msg,
                    cols.body_box.x + cols.body_box.width,
                    Pen::new(theme.faint, theme.ground),
                );
            }
        }
    }
}

/// The REFS list: the working tree, then everything that names a commit.
fn draw_git_refs(
    buf: &mut Buffer,
    cols: &GitColumns,
    git: &Git,
    changes: Option<&ChangesDto>,
    here: Option<SessionId>,
    view: &View,
    theme: &Theme,
) {
    if cols.refs_box.height == 0 {
        return;
    }
    let focused = view.focus == Focus::Refs;
    draw_box(buf, cols.refs_box, " REFS ", theme.border(focused), theme.ground);
    let area = cols.refs_rows;
    let bound = area.x + area.width;
    let rows = ref_rows(git, changes, here);
    // The footer is drawn before the empty check, not after it: the hit test
    // measures these rows unconditionally, so a box that skipped drawing them
    // left invisible buttons over its blank space.
    let verbs = crate::verbs::git_footer(ref_row_kind(&rows, git.refs_sel));
    let (list_h, footer_h) = git_split(area, &verbs);
    if footer_h > 0 {
        let footer = LRect::new(area.x, area.y + list_h, area.width, footer_h);
        draw_verb_footer(buf, footer, &verbs, theme);
    }
    let area = LRect::new(area.x, area.y, area.width, list_h);
    if rows.is_empty() {
        let msg = if git.loaded { "not a git repository" } else { "loading…" };
        put_str(buf, area.x, area.y, msg, bound, Pen::new(theme.faint, theme.ground));
        return;
    }

    let visible = area.height as usize;
    // Derived from the cursor rather than stored, which is what keeps the
    // selection on screen: `j` past the last visible row scrolls the list
    // instead of losing the highlight off the bottom of the box.
    let first = first_visible(git.refs_sel.min(rows.len().saturating_sub(1)), area.height);
    for (i, row) in rows.iter().skip(first).take(visible).enumerate() {
        let y = area.y + i as u16;
        let cursor = first + i == git.refs_sel && focused;
        let bg = row_ground(buf, area, y, cursor, theme);
        match row {
            RefRow::Header(name) => {
                put_str(buf, area.x, y, name, bound, Pen::new(theme.muted, bg));
            }
            RefRow::WorkingTree { dirty } => {
                let (text, fg) = match dirty {
                    0 => ("working tree clean".to_string(), theme.faint),
                    n => (format!("working tree · {n} changed"), theme.attention),
                };
                put_str(
                    buf,
                    area.x,
                    y,
                    &ellipsize(&text, area.width as usize),
                    bound,
                    Pen { fg, bg, bold: *dirty > 0 },
                );
            }
            // The status code is pinned between the marker and the name and only
            // the path is allowed to be cut, for the reason the rail pins it:
            // a row narrow enough to lose its tail is exactly the row that still
            // has to say whether the file was modified, added or untracked.
            RefRow::Change(ChangeRow::Conflicted { path }) => {
                put_str(buf, area.x, y, "!", bound, Pen { fg: theme.danger, bg, bold: true });
                put_str(
                    buf,
                    area.x + 2,
                    y,
                    &ellipsize(path, area.width.saturating_sub(2) as usize),
                    bound,
                    Pen::new(theme.danger, bg),
                );
            }
            RefRow::Change(ChangeRow::File { change, staged }) => {
                let code = change.code.chars().next().unwrap_or(' ').to_string();
                let code_fg = if *staged {
                    theme.ok
                } else if code == "?" {
                    theme.danger
                } else {
                    theme.attention
                };
                let tail = format!("+{} -{}", change.added, change.deleted);
                let tail_w = (tail.width() as u16).min(area.width);
                put_str(buf, area.x + 1, y, &code, bound, Pen::new(code_fg, bg));
                let name_w = area.width.saturating_sub(tail_w + 4) as usize;
                put_str(
                    buf,
                    area.x + 3,
                    y,
                    &ellipsize(&change.path, name_w),
                    bound.saturating_sub(tail_w),
                    Pen::new(theme.ink, bg),
                );
                put_str(
                    buf,
                    bound.saturating_sub(tail_w),
                    y,
                    &tail,
                    bound,
                    Pen::new(theme.faint, bg),
                );
            }
            RefRow::Change(_) => {}
            RefRow::Branch { entry, current, elsewhere } => {
                // The marker is `>`, not a pointing glyph: those are
                // East-Asian-ambiguous and render two cells wide in some
                // terminals, shifting every cell after them on the row.
                let mark = if *current { ">" } else { " " };
                let right = match elsewhere {
                    Some(path) => {
                        let leaf = path.rsplit('/').next().unwrap_or(path);
                        format!("⇢{leaf}")
                    }
                    None => drift(entry),
                };
                // Truncated first: `⇢{leaf}` is an unbounded worktree name, and
                // subtracting a wider-than-the-column string from the right
                // edge underflowed — a panic in debug, a vanished marker in
                // release. `name_w` was already guarded; this half was not.
                let right = ellipsize(&right, area.width.saturating_sub(2) as usize);
                let right_w = (right.width() as u16).min(area.width);
                let name_w = area.width.saturating_sub(right_w + 2) as usize;
                let fg = if *current {
                    theme.ok
                } else if entry.remote {
                    theme.faint
                } else {
                    theme.ink
                };
                put_str(buf, area.x, y, mark, bound, Pen::new(theme.ok, bg));
                put_str(
                    buf,
                    area.x + 1,
                    y,
                    &ellipsize(&entry.name, name_w),
                    bound.saturating_sub(right_w),
                    Pen { fg, bg, bold: *current },
                );
                if !right.is_empty() {
                    let colour = if elsewhere.is_some() { theme.muted } else { theme.attention };
                    put_str(
                        buf,
                        bound.saturating_sub(right_w),
                        y,
                        &right,
                        bound,
                        Pen::new(colour, bg),
                    );
                }
            }
            RefRow::Remote { name, url } => {
                let text =
                    ellipsize(&format!("{name}  {url}"), area.width.saturating_sub(1) as usize);
                put_str(buf, area.x + 1, y, &text, bound, Pen::new(theme.faint, bg));
            }
            RefRow::Tag(name) => {
                put_str(
                    buf,
                    area.x + 1,
                    y,
                    &ellipsize(name, area.width.saturating_sub(1) as usize),
                    bound,
                    Pen::new(theme.accent, bg),
                );
            }
            RefRow::Stash(dto) => {
                let text = format!("{}  {}", dto.index, dto.message);
                put_str(
                    buf,
                    area.x + 1,
                    y,
                    &ellipsize(&text, area.width.saturating_sub(1) as usize),
                    bound,
                    Pen::new(theme.ink, bg),
                );
            }
            RefRow::Worktree { dto, here } => {
                let leaf = dto.path.rsplit('/').next().unwrap_or(&dto.path);
                let tail = if *here {
                    "here".to_string()
                } else if dto.workspace.is_some() {
                    "open".to_string()
                } else {
                    String::new()
                };
                let tail_w = (tail.width() as u16).min(area.width);
                let label = format!("{leaf}  {}", dto.branch.as_deref().unwrap_or("detached"));
                put_str(
                    buf,
                    area.x + 1,
                    y,
                    &ellipsize(&label, area.width.saturating_sub(tail_w + 2) as usize),
                    bound.saturating_sub(tail_w),
                    Pen::new(if *here { theme.faint } else { theme.ink }, bg),
                );
                if !tail.is_empty() {
                    put_str(
                        buf,
                        bound.saturating_sub(tail_w),
                        y,
                        &tail,
                        bound,
                        Pen::new(theme.muted, bg),
                    );
                }
            }
        }
    }
}

/// The HISTORY list: one page of the log, scoped by what REFS chose.
fn draw_git_history(buf: &mut Buffer, cols: &GitColumns, git: &Git, view: &View, theme: &Theme) {
    if cols.hist_box.height == 0 {
        return;
    }
    let focused = view.focus == Focus::History;
    let title = format!(" HISTORY · {} ", git.scope.label());
    draw_box(
        buf,
        cols.hist_box,
        &ellipsize(&title, cols.hist_box.width.saturating_sub(2) as usize),
        theme.border(focused),
        theme.ground,
    );
    let area = cols.hist_rows;
    let bound = area.x + area.width;
    // Before the empty check — see `draw_git_refs`. The kind must match what
    // the hit test computes for an empty log, or the two disagree about which
    // rows are buttons.
    let kind =
        if git.log.is_empty() { crate::verbs::GitRow::None } else { crate::verbs::GitRow::Commit };
    let verbs = crate::verbs::git_footer(kind);
    let (list_h, footer_h) = git_split(area, &verbs);
    if footer_h > 0 {
        let footer = LRect::new(area.x, area.y + list_h, area.width, footer_h);
        draw_verb_footer(buf, footer, &verbs, theme);
    }
    let area = LRect::new(area.x, area.y, area.width, list_h);
    if git.log.is_empty() {
        let msg = if git.loaded { "no commits" } else { "loading…" };
        put_str(buf, area.x, area.y, msg, bound, Pen::new(theme.faint, theme.ground));
        return;
    }

    // Lanes are computed over the *whole* page, not the visible slice: a lane
    // opened by a merge above the fold still has to be drawn passing through
    // the rows on screen, and a graph that restarted at the scroll offset would
    // invent a different shape at every scroll position.
    let lanes = if area.width >= GIT_GRAPH_MIN_W {
        crate::graph::graph_rows(
            git.log.iter().map(|c| (c.id.as_str(), c.parents.as_slice())),
            GIT_MAX_LANES,
        )
    } else {
        Vec::new()
    };

    let visible = area.height as usize;
    let first = first_visible(git.hist_sel.min(git.log.len().saturating_sub(1)), area.height);
    // One column for every lane the page uses, so the sha and summary line up
    // down the list instead of stepping in and out with the branching.
    let graph_w = lanes.iter().map(|r| r.width().min(GIT_MAX_LANES)).max().unwrap_or(0) as u16;
    let graph_w = if lanes.iter().any(|r| r.overflow) { graph_w + 1 } else { graph_w };

    for (i, entry) in git.log.iter().skip(first).take(visible).enumerate() {
        let y = area.y + i as u16;
        let cursor = first + i == git.hist_sel && focused;
        let bg = row_ground(buf, area, y, cursor, theme);

        let short: String = entry.id.chars().take(7).collect();
        match lanes.get(first + i) {
            Some(row) => {
                let g = crate::graph::glyphs(row, GIT_MAX_LANES);
                // The node takes the accent so the eye can follow one branch
                // down the page; the lines around it stay quiet, or the column
                // reads as a wall.
                for (n, ch) in g.chars().enumerate() {
                    let fg = if n == row.lane { theme.accent } else { theme.rule };
                    put_str(buf, area.x + n as u16, y, &ch.to_string(), bound, Pen::new(fg, bg));
                }
            }
            None => put_str(buf, area.x, y, "●", bound, Pen::new(theme.accent, bg)),
        }
        let sha_x = area.x + graph_w.max(1) + 1;
        put_str(buf, sha_x, y, &short, bound, Pen::new(theme.muted, bg));

        // Ref chips sit between the sha and the summary, because that is where
        // the eye already is after reading the sha, and they are what makes one
        // commit in a page of them worth stopping at.
        let mut x = sha_x + 8;
        for r in &entry.refs {
            if r.kind == butai_protocol::api::RefKind::Head {
                continue; // Drawn as boldness on the branch beside it, not twice.
            }
            let head_here = entry.refs.iter().any(|o| o.kind == butai_protocol::api::RefKind::Head);
            let colour = match r.kind {
                butai_protocol::api::RefKind::Tag => theme.accent,
                butai_protocol::api::RefKind::Remote => theme.faint,
                _ => theme.ok,
            };
            let w = r.name.width() as u16 + 1;
            if x + w >= bound.saturating_sub(6) {
                break;
            }
            put_str(
                buf,
                x,
                y,
                &r.name,
                bound,
                Pen {
                    fg: colour,
                    bg,
                    bold: head_here && r.kind == butai_protocol::api::RefKind::Branch,
                },
            );
            x += w;
        }

        if x < bound {
            let summary = ellipsize(&entry.summary, bound.saturating_sub(x) as usize);
            put_str(buf, x, y, &summary, bound, Pen::new(theme.ink, bg));
        }
    }
}

/// The Docker page: stacks and their containers, beside the logs of the one
/// under the cursor.
fn draw_docker_page(
    buf: &mut Buffer,
    geom: &Geom,
    sys: &SysDto,
    ws: Option<&WorkspaceDetail>,
    docker: Option<&Docker>,
    view: &View,
    theme: &Theme,
) {
    let outer = geom.stage_box;
    let list_w = tree_width_with(outer.width, view.docker_w);
    let list_box = LRect::new(outer.x, outer.y, list_w, outer.height);
    let logs_box =
        LRect::new(outer.x + list_w, outer.y, outer.width.saturating_sub(list_w), outer.height);

    let cwd = ws.map(|w| w.cwd.as_str()).unwrap_or("");
    let stacks = project_stacks(sys, cwd);
    let rows = docker_rows(&stacks);
    let sel = docker.map(|d| d.sel).unwrap_or(0).min(rows.len().saturating_sub(1));

    draw_box(buf, list_box, " DOCKER ", theme.border(view.focus != Focus::Stage), theme.ground);
    let inner = LRect::new(
        list_box.x + 1,
        list_box.y + 1,
        list_w.saturating_sub(2),
        list_box.height.saturating_sub(2),
    );
    let bound = inner.x + inner.width;
    if rows.is_empty() {
        put_str(
            buf,
            inner.x,
            inner.y,
            "no running containers",
            bound,
            Pen::new(theme.faint, theme.ground),
        );
    }
    // Keep the cursor in view: a machine with many stacks outgrows the column
    // long before the terminal runs out of rows.
    let visible = inner.height as usize;
    let first = sel.saturating_sub(visible.saturating_sub(1));
    for (i, row) in rows.iter().skip(first).take(visible).enumerate() {
        let y = inner.y + i as u16;
        let cursor = first + i == sel && view.focus != Focus::Stage;
        let bg = theme.row_bg(cursor);
        for x in inner.x..bound {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_bg(bg);
            }
        }
        match row {
            DockerRow::Stack(si) => {
                let s = &stacks[*si];
                let status = if s.dto.running == s.dto.total {
                    "up".to_string()
                } else {
                    format!("{}/{}", s.dto.running, s.dto.total)
                };
                // A stack that is not this project's is dimmed rather than
                // hidden: it only shows at all when nothing here is ours.
                let fg = if s.mine { theme.ink } else { theme.faint };
                // A one-container stack stands for its container, so it wears
                // the same dot a container row does — without it a standalone
                // container was the one row on the page whose state you could
                // only read off the status column. A compose project gets the
                // marker that says it has rows underneath instead. Both are two
                // cells, so every header's label starts in the same column.
                let (marker, marker_fg) = match (s.expands(), s.dto.running > 0) {
                    (true, _) => ("▾", theme.faint),
                    (false, true) => ("●", theme.ok),
                    (false, false) => ("○", theme.faint),
                };
                put_str(buf, inner.x, y, marker, bound, Pen::new(marker_fg, bg));
                let status_w = status.width() as u16;
                let label =
                    ellipsize(&s.dto.label, inner.width.saturating_sub(status_w + 3) as usize);
                put_str(
                    buf,
                    inner.x + 2,
                    y,
                    &label,
                    bound.saturating_sub(status_w),
                    Pen::new(fg, bg),
                );
                put_str(
                    buf,
                    bound.saturating_sub(status_w),
                    y,
                    &status,
                    bound,
                    Pen::new(theme.ok, bg),
                );
            }
            DockerRow::Container { name, running, .. } => {
                let (glyph, fg) = if *running { ("●", theme.ok) } else { ("○", theme.faint) };
                put_str(buf, inner.x + 1, y, glyph, bound, Pen::new(fg, bg));
                let name = ellipsize(name, inner.width.saturating_sub(3) as usize);
                put_str(buf, inner.x + 3, y, &name, bound, Pen::new(theme.ink, bg));
            }
        }
    }

    let title = match docker.and_then(|d| d.following.as_deref()) {
        Some(name) => format!(" {name} · logs "),
        None => " logs ".to_string(),
    };
    draw_box(buf, logs_box, &title, theme.border(view.focus == Focus::Stage), theme.ground);
    // The pane's cells are blitted over the interior after this — see
    // `stage_rect`, which measures exactly that hole — so nothing is drawn
    // there except the placeholder before one is following.
    if docker.and_then(|d| d.logs).is_none() && logs_box.width > 4 {
        put_str(
            buf,
            logs_box.x + 2,
            logs_box.y + 1,
            "Enter to follow a container's logs",
            logs_box.x + logs_box.width,
            Pen::new(theme.faint, theme.ground),
        );
    }
    if logs_box.height >= 3 {
        put_str(
            buf,
            logs_box.x + 2,
            logs_box.y + logs_box.height - 2,
            "r restart · x stop · s shell · enter follow · q close",
            logs_box.x + logs_box.width,
            Pen::new(theme.faint, theme.ground),
        );
    }
}

/// Which pane the stage is showing: this client's choice, or the workspace's
/// own default when it has not made one.
///
/// One function because three things read it — the title, the rail's marker and
/// the connection itself — and a screen where they disagree is worse than any
/// of them being wrong alone: it says the stage holds one pane while showing
/// another.
pub fn staged_pane(ws: Option<&WorkspaceDetail>, view: &View) -> Option<PaneId> {
    let w = ws?;
    let known =
        |p: PaneId| w.agents.iter().any(|a| a.pane == p) || w.processes.iter().any(|q| q.pane == p);
    view.staged.filter(|p| known(*p)).or(w.stage)
}

/// What the stage box calls what it is showing, resolved from the DTOs rather
/// than from a pane the client cannot see inside.
fn stage_title(ws: Option<&WorkspaceDetail>, view: &View) -> String {
    let Some(w) = ws else { return " STAGE ".into() };
    let Some(stage) = staged_pane(ws, view) else { return " STAGE ".into() };
    let named = |p: PaneId| -> Option<String> {
        w.agents
            .iter()
            .find(|a| a.pane == p)
            .map(|a| agent_name(&a.title).to_string())
            .or_else(|| w.processes.iter().find(|x| x.pane == p).map(|x| x.name.clone()))
    };
    match named(stage) {
        Some(name) => format!(" STAGE · {name} "),
        None => " STAGE ".into(),
    }
}

/// One row of the CHANGES rail, headings included.
///
/// The rail is a flat list with section headings in it, and *the same list* is
/// what the cursor walks and what Enter reads. Drawing from one place and
/// dispatching from another is how "diff the row I am on" ends up off by the
/// number of headings above it — the daemon's `GitPane` builds exactly this
/// list for the same reason.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ChangeRow<'a> {
    /// A section heading. Selectable: it diffs the whole section.
    Header(&'a str),
    Conflicted {
        path: &'a str,
    },
    File {
        change: &'a FileChange,
        staged: bool,
    },
    Commit {
        id: &'a str,
        summary: &'a str,
    },
}

/// Lay the CHANGES rail out as rows, in the order they are drawn.
pub fn change_rows(c: &ChangesDto) -> Vec<ChangeRow<'_>> {
    let mut rows = Vec::new();
    // Conflicts first: they are what is blocking you, and unlike the other
    // sections a conflicted file is never also listed as ordinary unstaged
    // work — which would offer `s` on something that cannot be staged.
    if !c.conflicted.is_empty() {
        rows.push(ChangeRow::Header("Conflicts"));
        rows.extend(c.conflicted.iter().map(|f| ChangeRow::Conflicted { path: &f.path }));
    }
    if !c.unstaged.is_empty() {
        rows.push(ChangeRow::Header("Unstaged"));
        rows.extend(c.unstaged.iter().map(|f| ChangeRow::File { change: f, staged: false }));
    }
    if !c.staged.is_empty() {
        rows.push(ChangeRow::Header("Staged"));
        rows.extend(c.staged.iter().map(|f| ChangeRow::File { change: f, staged: true }));
    }
    if !c.recent_commits.is_empty() {
        rows.push(ChangeRow::Header("Commits"));
        rows.extend(
            c.recent_commits.iter().map(|k| ChangeRow::Commit { id: &k.id, summary: &k.summary }),
        );
    }
    rows
}

/// A resizable band of a rail, named by the focus that selects it.
///
/// Layout mode resizes *a section*, not "the thing under the cursor": which
/// rail the arrows widen follows from which section you are in, so the two
/// questions have one answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Agents,
    Processes,
    Changes,
}

impl Section {
    pub fn of(focus: Focus) -> Self {
        match focus {
            Focus::Processes => Section::Processes,
            Focus::Changes => Section::Changes,
            _ => Section::Agents,
        }
    }

    pub fn on_right_rail(self) -> bool {
        matches!(self, Section::Changes)
    }

    /// The section's name in the layout HUD, matching its rail header.
    pub fn label(self) -> &'static str {
        match self {
            Section::Agents => "AGENTS",
            Section::Processes => "PROCESSES",
            Section::Changes => "CHANGES",
        }
    }

    /// How tall it is right now, from the same `sections` split the rail draws.
    pub fn height(self, geom: RailGeom, rows: u16, want_system_h: u16) -> u16 {
        let s = crate::chrome::sections(geom, rows, want_system_h);
        match self {
            Section::Agents => s.agents_h,
            Section::Processes => s.procs_h,
            Section::Changes => s.changes_h,
        }
    }
}

/// A border the pointer can take hold of to resize the rails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailHandle {
    /// The edge between the left rail and the stage.
    LeftRail,
    /// The edge between the stage and the right rail.
    RightRail,
    /// The divider between AGENTS and PROCESSES.
    AgentsProcs,
    /// The divider between PROCESSES and SYSTEM.
    ProcsSystem,
}

/// A handle that is held, and whether the press had to enter LAYOUT mode to
/// hold it. A press made inside LAYOUT mode leaves the mode where it found it;
/// one made outside saves on release, the way leaving the mode does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RailDrag {
    pub handle: RailHandle,
    pub entered_layout: bool,
}

/// The handle under `(x, y)`, if any. Rails are only there on the pages that
/// draw them and outside zen, and the `[+ term]` button on the PROCESSES divider
/// keeps its cells.
pub fn rail_handle_at(cols: u16, rows: u16, view: &View, x: u16, y: u16) -> Option<RailHandle> {
    if view.zen || view.page.owns_full_width() || view.page == Page::Booth {
        return None;
    }
    let g = page_geom(cols, rows, view);
    let in_rows = |b: LRect| y >= b.y && y < b.y + b.height;
    if g.left_box.width > 0 && in_rows(g.left_box) {
        let edge = g.left_box.x + g.left_box.width - 1;
        if x == edge || x == g.stage_box.x {
            return Some(RailHandle::LeftRail);
        }
    }
    if g.right_box.width > 0 && in_rows(g.right_box) {
        let edge = g.stage_box.x + g.stage_box.width.saturating_sub(1);
        if x == g.right_box.x || x == edge {
            return Some(RailHandle::RightRail);
        }
    }
    let in_left = x >= g.left_box.x && x < g.left_box.x + g.left_box.width;
    if in_left && y == g.procs_sep {
        let (start, end) = procs_add_span(&g);
        if !(x >= start && x < end) {
            return Some(RailHandle::AgentsProcs);
        }
    }
    if in_left && y == g.system_sep {
        return Some(RailHandle::ProcsSystem);
    }
    None
}

/// A border between two of BOOTH's columns that the pointer can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoothHandle {
    /// The edge between FLEET and the stage.
    Fleet,
    /// The edge between the stage and COMPUTE.
    Compute,
}

/// The BOOTH border under `(x, y)`, if any. Both cells of an edge count — the
/// column's own border and the stage's — so the handle is two cells wide, as
/// the rails' is. Nothing when the columns have collapsed to the pane alone.
pub fn booth_handle_at(cols: u16, rows: u16, view: &View, x: u16, y: u16) -> Option<BoothHandle> {
    if view.page != Page::Booth || view.zen {
        return None;
    }
    let g = page_geom(cols, rows, view);
    let c = booth_columns_of(cols, &g, view);
    if c.fleet_box.width == 0 || y < c.stage_box.y || y >= c.stage_box.y + c.stage_box.height {
        return None;
    }
    // The key card hangs over the stage's left border.
    if booth_keys_card(cols, &g, view).is_some_and(|r| r.contains(x, y)) {
        return None;
    }
    // FLEET's top border carries the `[+]`, which is at its right end.
    if y == c.fleet_box.y {
        if let Some((start, end)) = fleet_new_span(c.fleet_box) {
            if x >= start && x < end {
                return None;
            }
        }
    }
    if x == c.fleet_box.x + c.fleet_box.width - 1 || x == c.stage_box.x {
        return Some(BoothHandle::Fleet);
    }
    if x == c.compute_box.x || x == c.stage_box.x + c.stage_box.width - 1 {
        return Some(BoothHandle::Compute);
    }
    None
}

/// The edge between the list column and the body on the DOCKER or GIT page, if
/// `(x, y)` is on it. Both cells of the edge count, as on the rails.
pub fn split_at(cols: u16, rows: u16, view: &View, x: u16, y: u16) -> Option<Page> {
    if view.zen || !matches!(view.page, Page::Docker | Page::Git) {
        return None;
    }
    let g = page_geom(cols, rows, view);
    let band = g.stage_box;
    if y < band.y || y >= band.y + band.height {
        return None;
    }
    let list_w = match view.page {
        Page::Docker => tree_width_with(band.width, view.docker_w),
        _ => git_columns(band, view.git_w)
            .refs_box
            .width
            .max(git_columns(band, view.git_w).hist_box.width),
    };
    (list_w > 0 && (x + 1 == band.x + list_w || x == band.x + list_w)).then_some(view.page)
}

/// Move a held DOCKER or GIT split to the pointer's column.
pub fn drag_split(view: &mut View, cols: u16, rows: u16, page: Page, x: u16) {
    let band = page_geom(cols, rows, view).stage_box;
    let want = Some((x + 1).saturating_sub(band.x));
    match page {
        Page::Docker => view.docker_w = want,
        _ => view.git_w = want,
    }
}

/// Hold a released DOCKER or GIT split to the width it was drawn at.
///
/// While the button is down the width is the pointer's own column, so a drag
/// the floors stopped picks up where the pointer comes back to. Once it is up
/// that number is about to be written to `[ui]`, and the honest one to write is
/// what was on screen rather than wherever the pointer overshot to.
pub fn settle_split(view: &mut View, cols: u16, rows: u16, page: Page) {
    let band = page_geom(cols, rows, view).stage_box;
    match page {
        Page::Docker => {
            if let Some(w) = view.docker_w {
                let drawn = tree_width_with(band.width, Some(w));
                if drawn > 0 {
                    view.docker_w = Some(drawn);
                }
            }
        }
        _ => {
            if let Some(w) = view.git_w {
                let drawn = git_list_width(band.width, Some(w));
                if drawn > 0 {
                    view.git_w = Some(drawn);
                }
            }
        }
    }
}

/// [`settle_split`] for BOOTH's borders. Only a width that was set is settled:
/// the column nobody dragged keeps working its width out for itself.
pub fn settle_booth(view: &mut View, cols: u16, rows: u16) {
    let g = page_geom(cols, rows, view);
    let c = booth_columns_of(cols, &g, view);
    // Both are zero when BOOTH has collapsed to the pane alone, and then the
    // drawn width says nothing about what was asked for.
    if c.fleet_box.width == 0 {
        return;
    }
    if view.booth_w.fleet.is_some() {
        view.booth_w.fleet = Some(c.fleet_box.width);
    }
    if view.booth_w.compute.is_some() {
        view.booth_w.compute = Some(c.compute_box.width);
    }
}

/// Move a held BOOTH border to the pointer's column. As with the rails the
/// target is the pointer's own cell, so a drag the floors stopped picks up where
/// the pointer comes back to.
pub fn drag_booth(view: &mut View, cols: u16, rows: u16, handle: BoothHandle, x: u16) {
    let g = page_geom(cols, rows, view);
    let c = booth_columns_of(cols, &g, view);
    match handle {
        BoothHandle::Fleet => {
            view.booth_w.fleet = Some((x + 1).saturating_sub(c.fleet_box.x));
        }
        BoothHandle::Compute => {
            let edge = c.compute_box.x + c.compute_box.width;
            view.booth_w.compute = Some(edge.saturating_sub(x));
        }
    }
}

/// Move a held handle to the pointer at `(x, y)`.
///
/// The target is the pointer's own cell rather than a delta from the last
/// event, so a drag that the floors stopped picks up again exactly where the
/// pointer comes back to, instead of carrying the cells it could not move.
pub fn drag_rail(view: &mut View, cols: u16, rows: u16, handle: RailHandle, x: u16, y: u16) {
    let g = page_geom(cols, rows, view);
    let want = system_h_wanted(&view.gauges);
    match handle {
        RailHandle::LeftRail => {
            let target = (x + 1).saturating_sub(g.left_box.x) as i32;
            resize_rail(&mut view.geom, cols, true, (target - g.left_box.width as i32) as i16);
        }
        RailHandle::RightRail => {
            let edge = (g.right_box.x + g.right_box.width) as i32;
            let target = edge - x as i32;
            resize_rail(&mut view.geom, cols, false, (target - g.right_box.width as i32) as i16);
        }
        RailHandle::AgentsProcs => {
            let by = y as i32 - g.procs_sep as i32;
            resize_section(&mut view.geom, rows, Section::Agents, by as i16, want);
        }
        RailHandle::ProcsSystem => {
            let by = y as i32 - g.system_sep as i32;
            resize_section(&mut view.geom, rows, Section::Processes, by as i16, want);
        }
    }
}

/// Widen or narrow a rail by `delta` cells.
///
/// Clamped to the configured bounds and, on top of that, capped so the two
/// rails always leave [`MIN_STAGE_W`] for the stage — otherwise growing a rail
/// on a narrow terminal trips the fallback that collapses both to nothing, and
/// the key appears to do the opposite of what it says.
pub fn resize_rail(geom: &mut RailGeom, cols: u16, left: bool, delta: i16) {
    use crate::chrome::{MIN_STAGE_W, RAIL_MAX_W, RAIL_MIN_W};
    let other = if left { geom.right_w } else { geom.left_w };
    // Never let the cap drop below the floor: `clamp` requires `lo <= hi`, and
    // on a genuinely tiny terminal the drawing's own fallback still applies.
    let hi = RAIL_MAX_W.min(cols.saturating_sub(MIN_STAGE_W + other)).max(RAIL_MIN_W);
    let w = if left { &mut geom.left_w } else { &mut geom.right_w };
    *w = w.saturating_add_signed(delta).clamp(RAIL_MIN_W, hi);
}

/// Grow or shrink one section by `delta` rows.
///
/// The heights start out automatic, so the first keypress seeds them from what
/// is on screen — after that they are literal row counts and `Chrome::compute`
/// only fits them to the rail.
pub fn resize_section(
    geom: &mut RailGeom,
    rows: u16,
    section: Section,
    delta: i16,
    want_system_h: u16,
) {
    use crate::chrome::{SECTION_MIN_H, SYSTEM_MAX_H};
    let seed = crate::chrome::sections(*geom, rows, want_system_h);
    // The upper bound only stops a runaway key-repeat from storing an absurd
    // number; the real fitting happens at draw time, against a rail height this
    // client may not share with the next one. It has to stay above the floor,
    // since `clamp` requires `lo <= hi`.
    let rail_h = rows.saturating_sub(4).max(SECTION_MIN_H);
    let resize = |cur: u16, by: i16| cur.saturating_add_signed(by).clamp(SECTION_MIN_H, rail_h);
    match section {
        // AGENTS has nothing above it, so it grows by taking from PROCESSES —
        // the mirror image of PROCESSES' own move.
        Section::Agents => geom.procs_h = Some(resize(seed.procs_h, -delta)),
        Section::Processes => {
            // What PROCESSES gains comes out of SYSTEM, so AGENTS stays exactly
            // where the user last put it. SYSTEM may have less to give than was
            // asked for, so PROCESSES takes what it actually got rather than
            // assuming the full delta.
            let system = seed.system_h.saturating_add_signed(-delta).min(SYSTEM_MAX_H);
            let moved = seed.system_h as i32 - system as i32;
            geom.system_h = Some(system);
            geom.procs_h = Some(resize(seed.procs_h, moved as i16));
        }
        // CHANGES is the whole right rail: there is no neighbour to take rows
        // from, so its height is the rail's and only the rail's width moves.
        Section::Changes => {}
    }
}

/// A rail band whose height `[ui]` stores.
///
/// [`Section`] is the same rail seen from LAYOUT mode, where a drag moves a
/// *boundary* and one gesture therefore writes two fields. The SETTINGS page
/// names the stored keys instead — a row that says `[ui] system_height` had
/// better set `system_height` — so it needs the bands rather than the
/// boundaries between them. Both land in the same struct through the same
/// floor, which is the part that must not be duplicated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    Procs,
    System,
}

impl Band {
    fn slot(self, geom: &mut RailGeom) -> &mut Option<u16> {
        match self {
            Band::Procs => &mut geom.procs_h,
            Band::System => &mut geom.system_h,
        }
    }

    /// The gauges top out where the block becomes padding; the other two are
    /// bounded only by the rail they live in.
    fn ceiling(self) -> u16 {
        match self {
            Band::System => SYSTEM_MAX_H,
            Band::Procs => u16::MAX,
        }
    }

    /// What the band is drawing at right now, stored or automatic — which is
    /// what a nudge has to start from, so the first `+` grows what is on screen
    /// rather than jumping to a number nobody chose.
    pub fn height(self, geom: RailGeom, rows: u16, want_system_h: u16) -> u16 {
        let s = crate::chrome::sections(geom, rows, want_system_h);
        match self {
            Band::Procs => s.procs_h,
            Band::System => s.system_h,
        }
    }
}

/// Pin a band's height, or clear it back to sizing itself to the terminal.
///
/// The clamp is [`resize_section`]'s, deliberately: the two gestures write the
/// same fields, and a floor that held for a drag but not for a keypress would
/// be a rail you could type into a state you could not drag it into.
pub fn set_band(geom: &mut RailGeom, rows: u16, band: Band, value: Option<u16>) {
    let rail_h = rows.saturating_sub(4).max(SECTION_MIN_H);
    let hi = rail_h.min(band.ceiling()).max(SECTION_MIN_H);
    *band.slot(geom) = value.map(|v| v.clamp(SECTION_MIN_H, hi));
}

/// Grow or shrink a band from whatever it is drawing at.
pub fn nudge_band(geom: &mut RailGeom, rows: u16, band: Band, delta: i16, want_system_h: u16) {
    let from = band.height(*geom, rows, want_system_h);
    set_band(geom, rows, band, Some(from.saturating_add_signed(delta)));
}

/// What the footer says while layout mode is on.
pub fn layout_hud(view: &View, cols: u16, rows: u16) -> String {
    let section = Section::of(view.focus);
    let (rail, w) = if section.on_right_rail() {
        ("right", view.geom.right_w)
    } else {
        ("left", view.geom.left_w)
    };
    let _ = cols;
    let h = section.height(view.geom, rows, system_h_wanted(&view.gauges));
    // Two hints where there was one: kept short enough that the footer's
    // buttons do not paint over "esc save" on a 100-column terminal.
    format!("LAYOUT (every tab)  ←/→ {rail} {w}  ↑/↓ {} {h}  esc save", section.label())
}

pub const PROCS_ADD_LABEL: &str = "[+ term]";

/// The `[+]` on BOOTH's FLEET border: open a folder as a new workspace.
///
/// A second spelling of `n` and the tab bar's `[+ new]`, in the corner the
/// other two lists put theirs. Bare, because the project rows below already
/// wear a `[+]` for "start an agent here", and because FLEET can be as narrow as
/// 22 columns; the name of what it does is in the tab bar's button.
pub const FLEET_NEW_LABEL: &str = "[+]";

/// Where [`FLEET_NEW_LABEL`] sits on the top rule of `fleet_box`, as `(start,
/// end)` columns. `None` when the box is too narrow to carry it beside the
/// title, so a press can never land on text.
pub fn fleet_new_span(fleet_box: LRect) -> Option<(u16, u16)> {
    // ` FLEET (N) ` with room for a two-digit N, the button, and a rule between.
    const TITLE_AND_RULE: u16 = 14;
    let w = FLEET_NEW_LABEL.width() as u16;
    if fleet_box.width < TITLE_AND_RULE + w + 1 {
        return None;
    }
    let end = fleet_box.right().saturating_sub(1);
    Some((end.saturating_sub(w), end))
}

/// The `[?]` beside [`FLEET_NEW_LABEL`]: BOOTH's keys, on a card that floats
/// over the stage until it is closed.
///
/// A click and not a hover, because butai asks the terminal for motion only
/// while a button is held (see `term::ENABLE`), so a pointer resting on the
/// chip is never reported.
pub const FLEET_KEYS_LABEL: &str = "[?]";

/// Where [`FLEET_KEYS_LABEL`] sits, one column of rule left of the `[+]`.
/// `None` when the title would have to give way to it.
pub fn fleet_keys_span(fleet_box: LRect) -> Option<(u16, u16)> {
    const TITLE_AND_RULE: u16 = 14;
    let (new, _) = fleet_new_span(fleet_box)?;
    let w = FLEET_KEYS_LABEL.width() as u16;
    if new < fleet_box.x + TITLE_AND_RULE + w + 1 {
        return None;
    }
    Some((new - 1 - w, new - 1))
}

/// The order chip on FLEET's bottom border: `[tree v]`, `[needs you v]`. A
/// press opens the order menu, as `o` does.
pub fn fleet_order_label(order: FleetOrder) -> String {
    format!("[{} v]", order.label())
}

/// Where [`fleet_order_label`] sits on the bottom border, right-aligned one
/// column of rule in from the corner. `None` when the box is too narrow to
/// keep the position (` 12–30 of 64 `) beside it.
pub fn fleet_order_span(fleet_box: LRect, order: FleetOrder) -> Option<(u16, u16)> {
    const POSITION: u16 = 16;
    let w = fleet_order_label(order).chars().count() as u16;
    let end = fleet_box.right().saturating_sub(2);
    let start = end.checked_sub(w)?;
    (start >= fleet_box.x + 2 + POSITION).then_some((start, end))
}

/// What the key card lists: every key the fleet answers, in the order the
/// rows of `docs/keys.md` give them.
pub const BOOTH_KEYS: &[(&str, &str)] = &[
    ("j k", "walk the rows"),
    ("pgdn", "a page down · pgup, a page up"),
    ("home", "the top · end, the bottom"),
    ("o", "the order: tree, needs you, a-z…"),
    ("J K", "move the row, in your own order"),
    ("enter", "go there: the agent, or the project"),
    ("a", "start an agent · on a machine, a folder"),
    ("w", "a worktree: go to one, or make one"),
    ("M", "move the agent to another worktree"),
    ("A", "pick which agent"),
    ("x", "end the row · a project asks first"),
    ("F", "fork the agent: a copy of its chat"),
    ("z", "fold this machine or project"),
    ("Z", "fold every project"),
    ("tab", "the preview"),
    ("m", "the row's menu"),
    ("n", "open a folder as a workspace"),
    ("alt-w", "the keyboard back to the fleet"),
    ("alt-0", "BOOTH, from anywhere"),
    ("?", "this card · esc closes it"),
];

/// The card's two legend lines under the keys: the buttons, then the marks.
fn booth_keys_legend() -> [Vec<(&'static str, Role, bool)>; 2] {
    [
        vec![
            ("↗", Role::Ink, true),
            (" go  ", Role::Faint, false),
            ("✕", Role::Danger, true),
            (" end  ", Role::Faint, false),
            ("+", Role::Accent, true),
            (" agent/folder  ", Role::Faint, false),
            ("━", Role::Danger, true),
            (" news", Role::Faint, false),
        ],
        vec![
            ("▲", Role::Danger, true),
            (" asks ", Role::Faint, false),
            ("●", Role::Info, true),
            (" new ", Role::Faint, false),
            ("■", Role::Danger, true),
            (" crash ", Role::Faint, false),
            ("○", Role::Faint, false),
            (" read ", Role::Faint, false),
            ("–", Role::Faint, false),
            (" exit ", Role::Faint, false),
            ("·", Role::Faint, false),
            (" idle", Role::Faint, false),
        ],
    ]
}

const BOOTH_KEYS_W: u16 = 50;

/// Where the key card is drawn, hanging off FLEET's right border at its top.
/// `None` when it is closed, off BOOTH, or the stage is too short for it.
pub fn booth_keys_card(cols: u16, geom: &Geom, view: &View) -> Option<LRect> {
    if !view.booth_keys || view.page != Page::Booth || view.zen {
        return None;
    }
    let c = booth_columns_of(cols, geom, view);
    let h = BOOTH_KEYS.len() as u16 + 5;
    if c.fleet_box.width == 0 || c.stage_box.height < h || cols < BOOTH_KEYS_W {
        return None;
    }
    let x = (c.fleet_box.right() + 1).min(cols - BOOTH_KEYS_W);
    Some(LRect::new(x, c.stage_box.y + 1, BOOTH_KEYS_W, h))
}

/// Paint the key card. Drawn with the modals, after the stage's pane has been
/// blitted, so the pane cannot paint over it.
pub fn draw_booth_keys(buf: &mut Buffer, cols: u16, rows: u16, view: &View, theme: &Theme) {
    let Some(r) = booth_keys_card(cols, &page_geom(cols, rows, view), view) else { return };
    let bg = theme.surface;
    for y in r.y..r.y + r.height {
        fill_row(buf, r.x, y, r.right(), bg);
    }
    draw_box(buf, r, " BOOTH KEYS ", theme.accent, bg);
    let bound = r.right() - 1;
    put_str(buf, bound - 6, r.y, " esc ", bound, Pen::new(theme.faint, bg));
    let mut y = r.y + 1;
    for (key, what) in BOOTH_KEYS {
        put_str(buf, r.x + 2, y, key, bound, Pen { fg: theme.accent, bg, bold: true });
        put_str(buf, r.x + 9, y, what, bound, Pen::new(theme.ink, bg));
        y += 1;
    }
    for x in r.x + 1..bound {
        put_str(buf, x, y, "─", bound, Pen::new(theme.rule, bg));
    }
    y += 1;
    for line in booth_keys_legend() {
        let mut x = r.x + 2;
        for (s, role, bold) in line {
            put_str(buf, x, y, s, bound, Pen { fg: theme.role(role), bg, bold });
            x += s.chars().count() as u16;
        }
        y += 1;
    }
}
/// Columns one group of the card takes: the key column, then the words.
const KEY_CARD_KEY_W: u16 = 11;
const KEY_CARD_COL_W: u16 = 40;

/// Where the key card is drawn, centred on the screen. Two groups side by side
/// when there is room, one column otherwise; `None` when it is closed, off the
/// workbench, or the terminal is too small to hold it whole.
pub fn keys_card_rect(cols: u16, rows: u16, view: &View) -> Option<LRect> {
    if !view.keys_card || view.page != Page::Agents {
        return None;
    }
    let lines = |groups: &[(&str, &[(&str, &str)])]| -> u16 {
        groups.iter().map(|(_, r)| r.len() as u16 + 2).sum::<u16>()
    };
    let foot = crate::keycard::KEY_CARD_FOOT.chars().count() as u16 + 4;
    let (w, body) = if cols >= 2 * KEY_CARD_COL_W + 4 {
        let left = lines(&crate::keycard::KEY_CARD[..2]);
        let right = lines(&crate::keycard::KEY_CARD[2..]);
        ((2 * KEY_CARD_COL_W + 4).max(foot), left.max(right))
    } else {
        (KEY_CARD_COL_W + 4, lines(&crate::keycard::KEY_CARD))
    };
    let h = body + 3;
    if cols < w.min(KEY_CARD_COL_W + 4) || rows < h + 2 {
        return None;
    }
    let w = w.min(cols);
    Some(LRect::new((cols - w) / 2, (rows - h) / 2, w, h))
}

/// Paint the key card, with the modals, so a pane cannot draw over it.
pub fn draw_keys_card(buf: &mut Buffer, cols: u16, rows: u16, view: &View, theme: &Theme) {
    let Some(r) = keys_card_rect(cols, rows, view) else { return };
    let bg = theme.surface;
    for y in r.y..r.y + r.height {
        fill_row(buf, r.x, y, r.right(), bg);
    }
    draw_box(buf, r, " KEYS ", theme.accent, bg);
    let bound = r.right() - 1;
    put_str(buf, bound - 6, r.y, " esc ", bound, Pen::new(theme.faint, bg));
    let two = r.width >= 2 * KEY_CARD_COL_W + 4;
    let mut draw_groups = |groups: &[(&str, &[(&str, &str)])], x: u16| {
        let mut y = r.y + 1;
        for (head, keys) in groups {
            put_str(buf, x, y, head, bound, Pen { fg: theme.muted, bg, bold: true });
            y += 1;
            for (key, what) in keys.iter() {
                put_str(buf, x + 1, y, key, bound, Pen { fg: theme.accent, bg, bold: true });
                put_str(buf, x + 1 + KEY_CARD_KEY_W, y, what, bound, Pen::new(theme.ink, bg));
                y += 1;
            }
            y += 1;
        }
    };
    if two {
        draw_groups(&crate::keycard::KEY_CARD[..2], r.x + 2);
        draw_groups(&crate::keycard::KEY_CARD[2..], r.x + 2 + KEY_CARD_COL_W);
    } else {
        draw_groups(&crate::keycard::KEY_CARD, r.x + 2);
    }
    let y = r.y + r.height - 2;
    put_str(buf, r.x + 2, y, crate::keycard::KEY_CARD_FOOT, bound, Pen::new(theme.faint, bg));
}

pub const AGENTS_ADD_LABEL: &str = "[+ agent]";

/// The `[+ agent]` label, naming the pinned agent when there is one.
///
/// A pinned button spawns on a single click with nothing in between, so the
/// label is the only place the user can see what that click is about to do —
/// `[+ claude]` rather than a `[+ agent]` that quietly stopped asking. Falls
/// back to the generic word when the rail is too narrow to spell the name
/// without running into the ` AGENTS ` title, which starts at `x + 2`.
pub fn agents_add_label(pinned: Option<&str>, left_box: LRect) -> String {
    let room = left_box.width.saturating_sub(12) as usize;
    match pinned {
        Some(name) if name.width() + 4 <= room => format!("[+ {name}]"),
        _ => AGENTS_ADD_LABEL.to_string(),
    }
}

/// Where that label sits — the draw and the click both go through this, and
/// both pass the label they mean, because a pinned name is a different width
/// from `[+ agent]` and a right-aligned button measured against the wrong one
/// lands a column off.
pub fn agents_add_span_for(geom: &Geom, label: &str) -> (u16, u16) {
    let w = label.width() as u16;
    let end = geom.left_box.right().saturating_sub(1);
    (end.saturating_sub(w), end)
}

/// The `[+ term]` button on the PROCESSES separator.
pub fn procs_add_span(geom: &Geom) -> (u16, u16) {
    let w = PROCS_ADD_LABEL.width() as u16;
    let end = geom.left_box.right().saturating_sub(1);
    (end.saturating_sub(w), end)
}

/// Draw a section's verbs into `area`, the dangerous ones in the danger colour.
///
/// All three verb footers — AGENTS, PROCESSES and CHANGES — go through this,
/// because the text and the colouring both have to come from the same
/// [`crate::verbs::layout`] the hit-test reads back. A surface that decided for
/// itself where a verb had been drawn is how a button ends up one column off
/// the word it is under.
fn draw_verb_footer(buf: &mut Buffer, area: LRect, verbs: &[crate::verbs::Verb], theme: &Theme) {
    let bound = area.x + area.width;
    let (width, rows) = (area.width as usize, area.height as usize);
    for (i, line) in crate::verbs::lines(verbs, width, rows).into_iter().enumerate() {
        let y = area.y + i as u16;
        put_str(buf, area.x, y, &line, bound, Pen::new(theme.faint, theme.ground));
    }
    for span in crate::verbs::layout(verbs, width, rows) {
        let Some(v) = verbs.iter().find(|v| v.key == span.key) else { continue };
        if !v.danger {
            continue;
        }
        let y = area.y + span.row as u16;
        for x in span.start..span.end {
            if let Some(cell) = buf.cell_mut((area.x + x as u16, y)) {
                cell.set_fg(theme.danger);
            }
        }
    }
}

/// Which verb a click at `col` in a left-rail section's footer row lands on.
///
/// Reads back the same packing [`draw_verb_footer`] drew, so the word and the
/// button are the same columns by construction.
pub fn rail_verb_at(verbs: &[crate::verbs::Verb], width: u16, col: u16) -> Option<char> {
    crate::verbs::hit(verbs, width as usize, crate::verbs::RAIL_FOOTER_ROWS, 0, col as usize)
}

/// Which kind of row the CHANGES cursor is on, in the verb table's vocabulary.
///
/// The table keys off *what is selected* — that is the whole point of it: the
/// rail used to offer `s stage` with a commit selected, and nothing at all with
/// a conflict.
pub fn changes_row_kind(c: &ChangesDto, sel: usize) -> crate::verbs::ChangesRow {
    use crate::verbs::ChangesRow;
    match change_rows(c).get(sel) {
        Some(ChangeRow::Conflicted { .. }) => ChangesRow::Conflict,
        Some(ChangeRow::File { staged: false, .. }) => ChangesRow::Unstaged,
        Some(ChangeRow::File { staged: true, .. }) => ChangesRow::Staged,
        Some(ChangeRow::Commit { .. }) => ChangesRow::Commit,
        // A header, or a cursor past the end of a rail that has shrunk.
        _ => ChangesRow::None,
    }
}

/// What the CHANGES rail can do right now, for the row the cursor is on.
pub fn changes_verbs(c: &ChangesDto, sel: usize) -> Vec<crate::verbs::Verb> {
    crate::verbs::changes_footer(changes_row_kind(c, sel), c.ahead)
}

/// How the rail splits between its list and its verb row(s).
///
/// Returns the list's height; the rest of `changes_rows` is the footer. Both
/// the drawing and the hit-test go through this, so a click on a verb cannot
/// land on the file above it.
pub fn changes_split(geom: &Geom) -> (u16, u16) {
    let rows = geom.changes_rows;
    let footer = crate::verbs::changes_footer_rows(rows.width as usize) as u16;
    let footer = footer.min(rows.height);
    (rows.height - footer, footer)
}

/// CHANGES. Returns [`Painted::wants_anim`] for the rail, the way
/// [`draw_left_rail`] does: a path too long for the name column is
/// marquee-scrolling on [`View::tick`], and the clock that turns `tick` only
/// runs while a frame asks for it.
///
/// The rail dropped [`draw_row`]'s answer and had nowhere to put it, which was
/// free while the loop repainted four times a second regardless. It stopped
/// being free the moment the repaint was gated: a marquee nobody asks a clock
/// for advances on whatever unrelated frame comes along next — the five-second
/// heartbeat, twenty phases later — so the path does not scroll slowly, it
/// jumps. The column is about sixteen cells wide at the default rail, which is
/// narrower than almost any real path, so this is the ordinary case rather than
/// the long one.
fn draw_right_rail(
    buf: &mut Buffer,
    geom: &Geom,
    ws: Option<&WorkspaceDetail>,
    view: &View,
    theme: &Theme,
) -> bool {
    let mut scrolling = false;
    let changes = ws.and_then(|w| w.changes.as_ref());
    let label = changes
        .map(|c| changes_label(c, geom.right_box.width))
        .unwrap_or_else(|| " CHANGES ".into());
    draw_box(buf, geom.right_box, &label, theme.border(view.focus == Focus::Changes), theme.ground);
    let Some(c) = changes else { return scrolling };

    let area = geom.changes_rows;
    let bound = area.x + area.width;
    // The verb rows are pinned to the bottom and the list stops above them.
    let (list_h, footer_h) = changes_split(geom);
    let bottom = area.y + list_h;
    if footer_h > 0 {
        let footer = LRect::new(area.x, area.y + list_h, area.width, footer_h);
        draw_verb_footer(buf, footer, &changes_verbs(c, view.changes_sel), theme);
    }

    // The headings count as rows here, because they are rows the cursor can sit
    // on — so the list this scrolls is the built one, not the file count.
    let list = change_rows(c);
    let first = rail_first(view.changes_sel, list.len(), list_h);
    for (i, row) in list.into_iter().skip(first).enumerate() {
        let y = area.y + i as u16;
        if y >= bottom {
            break;
        }
        let cursor = first + i == view.changes_sel && view.focus == Focus::Changes;
        match row {
            ChangeRow::Header(name) => {
                // A heading has no status token and no marquee, so it is written
                // rather than drawn as a row — but it still takes the cursor
                // background, because a section is something you can act on.
                let bg = theme.row_bg(cursor);
                for x in area.x..bound {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_symbol(" ");
                        cell.set_bg(bg);
                    }
                }
                put_str(buf, area.x, y, name, bound, Pen::new(theme.muted, bg));
            }
            ChangeRow::Conflicted { path } => {
                let bg = theme.row_bg(cursor);
                for x in area.x..bound {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_symbol(" ");
                        cell.set_bg(bg);
                    }
                }
                put_str(buf, area.x + 2, y, path, bound, Pen::new(theme.danger, bg));
            }
            ChangeRow::File { change: f, staged } => {
                let stat = format!("+{} -{}", f.added, f.deleted);
                // The status code is pinned and only the path scrolls: a row
                // whose `M` slides away is a row that has stopped saying what
                // happened to the file, and the path is the only part of it too
                // long to fit in the first place.
                scrolling |= draw_row(
                    buf,
                    area,
                    y,
                    cursor,
                    false,
                    &f.code,
                    &f.path,
                    if staged { theme.ok } else { theme.attention },
                    &stat,
                    theme.faint,
                    view.tick,
                    theme,
                );
            }
            ChangeRow::Commit { id, summary } => {
                let bg = theme.row_bg(cursor);
                for x in area.x..bound {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_symbol(" ");
                        cell.set_bg(bg);
                    }
                }
                let short: String = id.chars().take(7).collect();
                let text =
                    ellipsize(&format!("{short} {summary}"), area.width.saturating_sub(2) as usize);
                put_str(buf, area.x + 2, y, &text, bound, Pen::new(theme.faint, bg));
            }
        }
    }
    scrolling
}

/// The footer's right-hand buttons, as one string because that is how they are
/// drawn — one `put_str` rather than four, so they cannot drift apart.
///
/// `[settings]` sits here rather than on the tab bar, where it used to be a
/// chip. The bar is *which project*, and this client's own configuration is not
/// one of them; the footer is already where the things that are about the
/// client and not the workspace live — the layout, the connection, the
/// reference. It replaced `[:cmd]`, which advertised a keystroke rather than a
/// place and was the one button here that opened a box to type in.
///
/// `[prompts]` took `[resize]`'s slot. Resizing the rails is still `alt-l`,
/// `C-b l` and `:layout`; the button now opens the template prompts.
pub const FOOTER_BUTTONS: &str = "[prompts] [detach] [help] [settings]";

/// Each footer button and the columns it occupies, or nothing when the screen
/// is too narrow for the row (in which case none of them was drawn either).
pub fn footer_button_spans(width: u16) -> Vec<(&'static str, u16, u16)> {
    if FOOTER_BUTTONS.len() as u16 + 2 > width {
        return Vec::new();
    }
    let start = width - FOOTER_BUTTONS.len() as u16;
    let mut out = Vec::new();
    let mut at = start;
    for label in FOOTER_BUTTONS.split(' ') {
        let w = label.len() as u16;
        out.push((
            match label {
                "[prompts]" => "[prompts]",
                "[detach]" => "[detach]",
                "[help]" => "[help]",
                _ => "[settings]",
            },
            at,
            at + w,
        ));
        at += w + 1;
    }
    out
}

/// The footer: what you are looking at on the left, an attention notice in the
/// middle, buttons on the right.
///
/// All three zones are measured before any of them is written. The daemon's
/// version bounds each one only by the screen edge, so below about 88 columns
/// they overwrite each other — which is the phone-width path, and visible on the
/// landing page today (see `TODO/tui-showpiece.md`).
fn draw_footer(
    buf: &mut Buffer,
    area: &LRect,
    ws: Option<&WorkspaceDetail>,
    host: Option<&str>,
    view: &View,
    theme: &Theme,
) {
    let y = area.y;
    let width = area.width;
    for x in area.x..area.x + width {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(" ");
            cell.set_bg(theme.status_bg);
        }
    }
    let buttons = FOOTER_BUTTONS;
    let notice = view.flash.clone().or_else(|| attention_notice(ws, view.page));

    // Right zone first: its start column is a hard bound for everything else.
    let mut right_start = width;
    if buttons.len() as u16 + 2 <= width {
        right_start = width - buttons.len() as u16;
        put_str(buf, right_start, y, buttons, width, Pen::new(theme.status_fg, theme.status_bg));
        // Two of these buttons name a page rather than an action, so those two
        // can be lit — and being lit is what says the second press is the way
        // back out. Overdrawn rather than split out of the string, because the
        // string is what the hit test measures.
        let lit = match view.page {
            Page::Settings => Some("[settings]"),
            Page::Help => Some("[help]"),
            _ => None,
        };
        if let Some(lit) = lit {
            if let Some((label, x, _)) =
                footer_button_spans(width).into_iter().find(|(l, _, _)| *l == lit)
            {
                let pen = Pen { fg: theme.ground, bg: theme.accent, bold: true };
                put_str(buf, x, y, label, width, pen);
            }
        }
    }

    // Centre the notice in what is left; its start bounds the left string.
    let mut mid_start = right_start;
    if let Some(text) = notice.as_deref() {
        let avail = right_start.saturating_sub(1);
        let want = text.chars().count() as u16;
        // Cut it down to what there is room for. Only when that leaves no room
        // for a readable fragment does it degrade to the bare marker — the
        // phone-width path, where the glyph is the part that matters and the
        // detail is what you go and look at.
        //
        // The cut is by *available width* rather than by the text's own length:
        // a long error on a wide screen used to take the same branch as a short
        // one on a phone and come out as a lone dot, which told you something
        // had happened and nothing about what.
        const MIN_READABLE: u16 = 12;
        let shortened;
        let (text, want) = if want + 2 <= avail {
            (text, want)
        } else if avail >= MIN_READABLE + 2 {
            shortened = ellipsize(text, avail.saturating_sub(2) as usize);
            let w = shortened.chars().count() as u16;
            (shortened.as_str(), w)
        } else {
            ("●", 1)
        };
        if want + 2 <= avail {
            mid_start = avail.saturating_sub(want) / 2;
            put_str(
                buf,
                mid_start,
                y,
                text,
                right_start,
                Pen::new(theme.attention, theme.status_bg),
            );
        }
    }

    // Layout mode takes the left zone outright: while it is on, every arrow
    // key means something else and the footer is where that is said.
    let left = match &view.layout {
        Some(_) => format!(" {}", layout_hud(view, width, area.y + 1)),
        None => ws
            .map(|w| {
                // The branch belongs here rather than only in the CHANGES
                // label: which branch you are on is the thing you most want to
                // be sure of before an agent starts writing, and the rail can
                // be scrolled, narrow, or shut.
                let branch =
                    w.changes.as_ref().map(|c| format!(" ({})", c.branch)).unwrap_or_default();
                // `host:/path` — scp's own spelling of "that path, on that
                // machine", which reads as such without being explained.
                //
                // A bare path stopped being unambiguous the moment a second
                // machine could be in the tab bar: `/home/me/proj` exists on all
                // of them. The tab chip already qualifies itself this way; the
                // footer was the last strip still implying there is only one
                // machine, and it is the strip that survives every page. `host`
                // is already `None` for a single-daemon client, so nothing
                // changes for anyone who has not connected a second.
                let at = match host {
                    Some(h) => format!("{h}:{}", w.cwd),
                    None => w.cwd.clone(),
                };
                format!(" {} {at}{branch}", w.name)
            })
            .unwrap_or_else(|| " butai".to_string()),
    };
    // The armed prefix goes on the end, bold, because it is a mode: until the
    // next keystroke the whole keyboard means something else, and the one thing
    // worse than not showing that is showing it quietly.
    let left = if view.prefix_armed { format!("{left} {}", view.prefix) } else { left };
    let left = ellipsize(&left, mid_start.saturating_sub(1) as usize);
    let pen = Pen { fg: theme.status_fg, bg: theme.status_bg, bold: view.prefix_armed };
    put_str(buf, area.x, y, &left, mid_start, pen);
}

/// "● claude is waiting" — the first agent that wants you, or nothing.
fn attention_notice(ws: Option<&WorkspaceDetail>, page: Page) -> Option<String> {
    let w = ws?;
    let a = w.agents.iter().find(|a| a.state == butai_protocol::api::AgentState::Waiting)?;
    // On a page that has hidden the AGENTS rail, this line is the only thing on
    // screen naming *which* agent is blocked. The rail's badge says that one is,
    // which is a bit; a two-cell badge cannot carry an identity, and the footer
    // is the other strip that survives every page. So it says more here, and
    // says how to get to it without losing the page you are on.
    if page.owns_full_width() && page != Page::Booth {
        Some(format!("● {} is waiting · alt-w", agent_name(&a.title)))
    } else {
        Some(format!("● {} is waiting", agent_name(&a.title)))
    }
}

/// The ALL AGENTS sprite for one row, resolved to a colour.
///
/// Public because the panel that uses it is drawn from the cross-workspace agent
/// list rather than from one `WorkspaceDetail`.
pub fn sprite_for(a: &AgentDto, fast_tick: u64, theme: &Theme) -> (String, Color, bool) {
    let (text, role, moving) = agent_sprite(a.state, a.exited, secs_since(a.started_ms), fast_tick);
    debug_assert_eq!(text.chars().count(), SPRITE_W);
    (text, theme.role(role), moving)
}

#[cfg(test)]
mod tests {

    /// Whatever the policy, the cursor has to be on screen — and it must not
    /// scroll when the whole list already fits, or a four-row rail would jump
    /// every time you moved down it.
    #[test]
    fn the_selection_is_always_inside_the_window() {
        for height in 1u16..8 {
            for sel in 0usize..12 {
                let first = first_visible(sel, height);
                assert!(first <= sel, "scrolled past the cursor: {sel} {height} -> {first}");
                assert!(
                    sel < first + height as usize,
                    "cursor below the window: {sel} {height} -> {first}"
                );
                if sel < height as usize {
                    assert_eq!(first, 0, "scrolled while the list still fit: {sel} {height}");
                }
            }
        }
    }
    use super::*;
    use butai_protocol::api::{AgentState, CommitDto, RepoState};
    use butai_protocol::SessionId;

    /// A scene with only the parts a test cares about filled in.
    fn scene<'a>(
        tabs: &'a [Tab<'a>],
        ws: Option<&'a WorkspaceDetail>,
        sys: &'a SysDto,
        all: &'a [AllAgentRow<'a>],
    ) -> Scene<'a> {
        Scene { workspace: ws, all_agents: all, ..Scene::new(tabs, sys) }
    }

    /// A BOOTH fleet: two machines, three workspaces, in connection order.
    fn booth_fleet<'a>(agents: &'a [AgentDto]) -> Vec<AllAgentRow<'a>> {
        vec![
            AllAgentRow {
                workspace: "butai",
                workspace_id: SessionId(1),
                agent: &agents[0],
                host: None,
                daemon: 0,
            },
            AllAgentRow {
                workspace: "butai",
                workspace_id: SessionId(1),
                agent: &agents[1],
                host: None,
                daemon: 0,
            },
            AllAgentRow {
                workspace: "caliper",
                workspace_id: SessionId(2),
                agent: &agents[2],
                host: None,
                daemon: 0,
            },
            AllAgentRow {
                workspace: "diffusion",
                workspace_id: SessionId(1),
                agent: &agents[3],
                host: Some("gpu-box"),
                daemon: 1,
            },
        ]
    }

    /// A fleet of any size, all on one machine in one workspace — for the tests
    /// that care about what each row says, not about the two-machine layout
    /// [`booth_fleet`] pins down.
    fn fleet_of(agents: &[AgentDto]) -> Vec<AllAgentRow<'_>> {
        agents
            .iter()
            .map(|a| AllAgentRow {
                workspace: "butai",
                workspace_id: SessionId(1),
                agent: a,
                host: None,
                daemon: 0,
            })
            .collect()
    }

    /// The projects behind [`booth_fleet`], as the fleet column assembles them:
    /// two on `local`, one on `gpu-box`, and `notes` — open with nothing running
    /// in it, which is the row the agent list cannot produce and the reason the
    /// fleet is built from the tab list instead.
    fn cwd_of(name: &str) -> &'static str {
        match name {
            "butai" => "/butai",
            "caliper" => "/caliper",
            "notes" => "/notes",
            _ => "/elsewhere",
        }
    }

    fn booth_spaces<'a>(all: &'a [AllAgentRow<'a>]) -> Vec<SpaceRow<'a>> {
        let mut tab = 0;
        let mut space = |name, id, daemon, first, n: usize, preferred| {
            tab += 1;
            SpaceRow {
                changes: 0,
                checkout: None,
                name,
                cwd: cwd_of(name),
                id: SessionId(id),
                daemon,
                agents: &all[first..first + n],
                first,
                preferred,
                tab: tab - 1,
            }
        };
        vec![
            space("butai", 1, 0, 0, 2, Some("claude")),
            space("caliper", 2, 0, 2, 1, Some("claude")),
            space("notes", 3, 0, 3, 0, Some("codex")),
            // Same id as `butai`, on the other machine — which is why a fold key
            // is a machine *and* an id, and never an id alone.
            space("diffusion", 1, 1, 3, 1, None),
        ]
    }

    fn machines<'a>(sys: &'a SysDto, all: &[AllAgentRow<'a>]) -> Vec<MachineRow<'a>> {
        ["local", "gpu-box"]
            .iter()
            .enumerate()
            .map(|(d, label)| MachineRow {
                label,
                sys,
                agents: all.iter().filter(|r| r.daemon == d).count(),
                live: true,
            })
            .collect()
    }

    /// A subagent is listed right under the agent that spawned it, its own helpers
    /// under it in turn, and an agent whose parent is not in the project stays at
    /// the top level rather than vanishing.
    #[test]
    fn subagents_nest_under_their_parent_to_any_depth() {
        let sys = SysDto::default();
        let mut agents = [
            agent(1, "lead", AgentState::Idle),
            agent(2, "alone", AgentState::Idle),
            agent(3, "worker", AgentState::Idle),
            agent(4, "helper", AgentState::Idle),
            agent(5, "orphan", AgentState::Idle),
        ];
        agents[2].parent = Some(PaneId(1));
        agents[3].parent = Some(PaneId(3));
        agents[4].parent = Some(PaneId(99));
        let all: Vec<AllAgentRow<'_>> = agents
            .iter()
            .map(|a| AllAgentRow {
                workspace: "butai",
                workspace_id: SessionId(1),
                agent: a,
                host: None,
                daemon: 0,
            })
            .collect();
        let ms = machines(&sys, &all);
        let spaces = [SpaceRow {
            name: "butai",
            cwd: "/butai",
            id: SessionId(1),
            daemon: 0,
            agents: &all,
            first: 0,
            preferred: None,
            tab: 0,
            checkout: None,
            changes: 0,
        }];
        let rows = booth_rows(&spaces, &ms, &Folds::default(), &Arrange::default());
        let tree: Vec<(String, u16, bool)> = rows
            .iter()
            .filter_map(|r| match r {
                BoothRow::Agent { row, depth, last, .. } => {
                    Some((row.agent.title.clone(), *depth, *last))
                }
                _ => None,
            })
            .filter(|(t, ..)| ["lead", "worker", "helper", "alone", "orphan"].contains(&t.as_str()))
            .collect();
        let want = |t: &str, d, l| (t.to_string(), d, l);
        assert_eq!(
            tree,
            [
                want("lead", 0, false),
                want("worker", 1, true),
                want("helper", 2, true),
                want("alone", 0, false),
                want("orphan", 0, true),
            ]
        );
        assert_eq!(agent_branch(0, 0, true), "");
        assert_eq!(agent_branch(1, 0, false), "├ ");
        assert_eq!(agent_branch(2, 0b10, true), "  └ ");
        assert_eq!(agent_branch(2, 0, true), "│ └ ");
    }

    /// Renaming the chat on the stage, in `a-z`, sorts it to another row — and
    /// the cursor, and with it the stage and the keyboard, goes with it rather
    /// than staying on the row number and handing you to its neighbour.
    ///
    /// Mutation check: drop the `row_in` move from [`FleetAnchor::hold`] and
    /// the first assertion lands on `delta`.
    #[test]
    fn a_chat_renamed_under_the_cursor_keeps_the_cursor() {
        let sys = SysDto::default();
        let name = Arrange { order: FleetOrder::Name, ..Default::default() };
        let title_at = |rows: &[BoothRow<'_>], sel: usize| match &rows[sel] {
            BoothRow::Agent { row, .. } => row.agent.title.clone(),
            other => panic!("not an agent row: {other:?}"),
        };
        let mut agents = [
            agent(1, "beta", AgentState::Idle),
            agent(2, "delta", AgentState::Idle),
            agent(3, "middle", AgentState::Idle),
            agent(4, "gpu", AgentState::Idle),
        ];
        let mut anchor = None;
        let mut sel;
        {
            let all = booth_fleet(&agents);
            let ms = machines(&sys, &all);
            let spaces = booth_spaces(&all);
            let rows = booth_rows(&spaces, &ms, &Folds::default(), &name);
            sel = rows
                .iter()
                .position(|r| matches!(r, BoothRow::Agent { row, .. } if row.agent.title == "beta"))
                .unwrap();
            assert!(!FleetAnchor::hold(&mut anchor, &rows, &mut sel), "nothing moved yet");
        }
        let was = sel;

        // claude's `/rename`: the title changes and `a-z` re-sorts the pair.
        agents[0].title = "✳ zulu".into();
        let all = booth_fleet(&agents);
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let rows = booth_rows(&spaces, &ms, &Folds::default(), &name);
        assert_eq!(title_at(&rows, was), "delta", "the rename moved the rows");
        assert!(FleetAnchor::hold(&mut anchor, &rows, &mut sel));
        assert_eq!(title_at(&rows, sel), "✳ zulu", "the cursor stays on the renamed chat");

        // A cursor the person moved is theirs: it is not dragged back.
        sel = was;
        assert!(!FleetAnchor::hold(&mut anchor, &rows, &mut sel));
        assert_eq!(title_at(&rows, sel), "delta");
    }

    /// Every order but the tree reorders projects within their machine and
    /// chats within their project — never across them, and never the machines.
    #[test]
    fn an_order_moves_rows_only_among_their_siblings() {
        let sys = SysDto::default();
        let mut agents = [
            agent(1, "zeta", AgentState::Idle),
            agent(2, "alpha", AgentState::Idle),
            agent(3, "middle", AgentState::Waiting),
            agent(4, "gpu", AgentState::Idle),
        ];
        agents[0].role = Some("worker".into());
        agents[1].role = Some("lead".into());
        let all = booth_fleet(&agents);
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let rows = |arrange: &Arrange| shape(&booth_rows(&spaces, &ms, &Folds::default(), arrange));
        let tree = rows(&Arrange::default());

        let name = Arrange { order: FleetOrder::Name, ..Default::default() };
        let by_name = rows(&name);
        assert_eq!(by_name.len(), tree.len());
        let pos = |rows: &[String], s: &str| rows.iter().position(|r| r.contains(s)).unwrap();
        assert!(pos(&by_name, "alpha") < pos(&by_name, "zeta"), "{by_name:?}");
        assert_eq!(by_name[0], tree[0], "machines keep their order");

        let role = Arrange { order: FleetOrder::Role, ..Default::default() };
        let by_role = rows(&role);
        assert!(pos(&by_role, "alpha") < pos(&by_role, "zeta"), "lead before worker: {by_role:?}");

        // `needs you`: caliper's chat is asking, so caliper heads `local`.
        let mut needs = Arrange { order: FleetOrder::NeedsYou, ..Default::default() };
        needs.rank_needs(&spaces, &ms);
        let by_need = rows(&needs);
        assert!(pos(&by_need, "space:caliper") < pos(&by_need, "space:butai"), "{by_need:?}");
        // And the ranking is a snapshot: the agent stopping asking moves nothing.
        let mut calm = agents.clone();
        calm[2].state = AgentState::Idle;
        let all2 = booth_fleet(&calm);
        let spaces2 = booth_spaces(&all2);
        let again = shape(&booth_rows(&spaces2, &ms, &Folds::default(), &needs));
        assert_eq!(again, by_need, "a state change moved a row under `needs you`");
    }

    /// `J`/`K` swap a project with its neighbour on the same machine, and a chat
    /// with its neighbour in the same project, and stop at the ends.
    #[test]
    fn a_custom_order_moves_one_row_past_its_neighbour() {
        let sys = SysDto::default();
        let agents = [
            agent(1, "one", AgentState::Idle),
            agent(2, "two", AgentState::Idle),
            agent(3, "three", AgentState::Idle),
            agent(4, "gpu", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let open = Folds::default();
        let mut arrange = Arrange { order: FleetOrder::Custom, ..Default::default() };
        arrange.custom = Ranking::of(&booth_rows(&spaces, &ms, &open, &arrange), &ms);

        let rows = booth_rows(&spaces, &ms, &open, &arrange);
        let caliper = *rows
            .iter()
            .find(|r| matches!(r, BoothRow::Space { space, .. } if space.name == "caliper"))
            .unwrap();
        assert!(arrange.custom.nudge(&caliper, &ms, -1));
        let after = shape(&booth_rows(&spaces, &ms, &open, &arrange));
        let pos = |s: &str| after.iter().position(|r| r == s).unwrap();
        assert!(pos("space:caliper") < pos("space:butai"), "{after:?}");
        // `diffusion` is alone on `gpu-box`: there is nowhere for it to go.
        let rows = booth_rows(&spaces, &ms, &open, &arrange);
        let diffusion = *rows
            .iter()
            .find(|r| matches!(r, BoothRow::Space { space, .. } if space.name == "diffusion"))
            .unwrap();
        assert!(!arrange.custom.nudge(&diffusion, &ms, -1), "it crossed a machine");

        // A chat moves within its project.
        let two = *rows
            .iter()
            .find(|r| matches!(r, BoothRow::Agent { row, .. } if row.agent.title == "two"))
            .unwrap();
        assert!(arrange.custom.nudge(&two, &ms, -1));
        let after = shape(&booth_rows(&spaces, &ms, &open, &arrange));
        let at = |t: &str| after.iter().position(|r| r.contains(t)).unwrap();
        assert!(at(":two:") < at(":one:"), "{after:?}");
    }

    /// The tab bar's chips follow the fleet's project order, and a list of the
    /// wrong length falls back to the plain one.
    #[test]
    fn the_tab_bar_follows_the_fleet_order() {
        let sys = SysDto::default();
        let agents = [
            agent(1, "one", AgentState::Idle),
            agent(2, "two", AgentState::Idle),
            agent(3, "three", AgentState::Waiting),
            agent(4, "gpu", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        assert_eq!(fleet_tab_order(&spaces, &ms, &Arrange::default(), 4), vec![0, 1, 2, 3]);
        let mut needs = Arrange { order: FleetOrder::NeedsYou, ..Default::default() };
        needs.rank_needs(&spaces, &ms);
        let order = fleet_tab_order(&spaces, &ms, &needs, 4);
        assert_eq!(order[0], 1, "caliper is asking, so its chip comes first: {order:?}");

        let names = ["butai", "caliper", "notes", "diffusion"].map(ws_summary);
        let tabs: Vec<Tab<'_>> = names.iter().map(|s| Tab::new(s, None, true)).collect();
        let view = View { tab_order: order.clone(), ..Default::default() };
        let geom = Chrome::compute(160, 40, false, view.geom, system_h_wanted(&view.gauges));
        let strip = tab_strip(&geom.tabbar, &tabs, &view, 1);
        let x = |t: usize| strip.spans[t].expect("four chips fit 160 columns").0;
        assert!(x(1) < x(0), "the chips are not in the fleet's order");
        let mut b = buf(160, 40);
        draw(&mut b, 160, 40, &scene(&tabs, None, &sys, &[]), &view, &Theme::default());
        assert!(text_of(&b, 0).contains("1:caliper"), "numbered by place: {}", text_of(&b, 0));

        assert_eq!(
            tab_order(&View { tab_order: vec![1], ..Default::default() }, 4),
            vec![0, 1, 2, 3]
        );
    }

    /// The bar has one chip per project, called by the project, and it speaks
    /// for every worktree behind it.
    #[test]
    fn the_tab_bar_has_one_chip_per_project() {
        let sys = SysDto::default();
        let mut sums = ["butai", "notes", "butai-fold", "tides"].map(ws_summary);
        sums[0].checkout = Some(checkout("main", 0));
        sums[2].checkout = Some(checkout("fold", 0));
        sums[2].cwd = "/code/butai-fold".into();
        sums[2].waiting = 1;
        let spaces: Vec<SpaceRow<'_>> = sums
            .iter()
            .enumerate()
            .map(|(tab, s)| SpaceRow {
                name: &s.name,
                cwd: &s.cwd,
                id: SessionId(tab as u64 + 1),
                daemon: 0,
                agents: &[],
                first: 0,
                preferred: None,
                tab,
                checkout: s.checkout.as_ref(),
                changes: 0,
            })
            .collect();
        let ms = machines(&sys, &[]);
        let order = fleet_tab_order(&spaces, &ms, &Arrange::default(), 4);
        let (tab_order_, tab_chip) = project_chips(&order, &spaces, |s| s.tab != 2);
        assert_eq!(tab_order_, vec![2, 1, 3], "the project stands where it was opened");
        assert_eq!(tab_chip, vec![2, 1, 2, 3]);

        // A worktree on its own still reads as its project.
        let mut tabs: Vec<Tab<'_>> = sums.iter().map(|s| Tab::new(s, None, true)).collect();
        assert_eq!(tabs[2].name, "butai");
        tabs[2].asks = true;
        let view = View { tab: 2, tab_order: tab_order_, tab_chip, ..Default::default() };
        let mut b = buf(160, 40);
        draw(&mut b, 160, 40, &scene(&tabs, None, &sys, &[]), &view, &Theme::default());
        let bar = text_of(&b, 0);
        assert!(bar.contains("[ 1:butai ! [x] ]") && bar.contains("2:notes"), "{bar}");
        assert!(bar.contains("3:tides") && !bar.contains("fold"), "{bar}");
        let geom = page_geom(160, 40, &view);
        assert!(tab_close_span(&geom.tabbar, &tabs, &view, 1).is_some());
        assert_eq!(tab_strip(&geom.tabbar, &tabs, &view, 1).spans[0], None);
    }

    /// A project with two worktrees open lists both on the AGENTS rail, the one
    /// on screen open with its agents under it, and says who is asking in the
    /// other. With one open the rail is what it always was.
    #[test]
    fn the_agents_rail_lists_the_projects_worktrees() {
        let sys = SysDto::default();
        let agents = [agent(1, "one", AgentState::Idle), agent(2, "two", AgentState::Waiting)];
        let mut ws = detail(vec![agents[0].clone()], None);
        ws.id = SessionId(7);
        let tree = |id, name: &str, asks| RailTree {
            id: SessionId(id),
            name: name.into(),
            note: String::new(),
            agents: 1,
            asks,
            unread: false,
        };
        let mut view = View { focus: Focus::Agents, ..Default::default() };
        assert!(matches!(rail_list(&ws.agents, ws.id, &view)[..], [RailRow::Agent(_)]));
        // The only one open still says there are others, or nobody would know.
        view.rail_closed = 1;
        let list = rail_list(&ws.agents, ws.id, &view);
        assert!(matches!(list[..], [RailRow::Agent(_), RailRow::Closed]), "{list:?}");
        let mut b = buf(160, 40);
        draw(&mut b, 160, 40, &scene(&[], Some(&ws), &sys, &[]), &view, &Theme::default());
        assert!(text_of(&b, 3).contains("1 worktree not open…"), "{}", text_of(&b, 3));

        view.rail_trees = vec![tree(5, "main", true), tree(7, "fold", false), tree(9, "x", false)];
        view.rail_closed = 2;
        let list = rail_list(&ws.agents, ws.id, &view);
        assert!(
            matches!(
                list[..],
                [
                    RailRow::Tree(0),
                    RailRow::Tree(1),
                    RailRow::Agent(_),
                    RailRow::Tree(2),
                    RailRow::Closed
                ]
            ),
            "{list:?}"
        );
        // Somebody else's workspace, before the list has caught up.
        assert_eq!(rail_list(&ws.agents, SessionId(1), &view).len(), 1);

        let mut b = buf(160, 40);
        draw(&mut b, 160, 40, &scene(&[], Some(&ws), &sys, &[]), &view, &Theme::default());
        let rail: Vec<String> =
            (2..7).map(|y| text_of(&b, y).chars().skip(1).take(26).collect()).collect();
        assert!(rail[0].starts_with("> main") && rail[0].contains("▲ 1"), "{rail:?}");
        assert!(rail[1].starts_with("v fold") && !rail[1].contains('1'), "{rail:?}");
        assert!(rail[2].contains("one") && rail[2].starts_with("  "), "{rail:?}");
        assert!(rail[4].contains("2 more not open"), "{rail:?}");
    }

    /// On BOOTH the bar scrolls to the project under the fleet's cursor and
    /// leaves the page where it is.
    #[test]
    fn on_booth_the_tab_bar_scrolls_to_the_cursors_project() {
        let sys = SysDto::default();
        let names: Vec<String> = (0..14).map(|i| format!("project-{i}")).collect();
        let sums: Vec<WorkspaceSummary> = names.iter().map(|n| ws_summary(n)).collect();
        let tabs: Vec<Tab<'_>> = sums.iter().map(|s| Tab::new(s, None, true)).collect();
        let view = View { page: Page::Booth, tab: 0, booth_tab: Some(12), ..Default::default() };
        let geom = page_geom(160, 40, &view);
        let strip = tab_strip(&geom.tabbar, &tabs, &view, 1);
        assert!(strip.spans[12].is_some(), "the cursor's project is off the bar");
        assert!(strip.spans[0].is_none(), "fourteen chips should not all fit");
        let mut b = buf(160, 40);
        draw(&mut b, 160, 40, &scene(&tabs, None, &sys, &[]), &view, &Theme::default());
        assert!(text_of(&b, 0).contains("13:project-12"), "{}", text_of(&b, 0));
    }

    /// The fleet list groups machine → workspace → agent, and **the order does
    /// not read agent state at all**.
    ///
    /// That is the property the whole page rests on: an urgency-sorted list was
    /// measured travelling ~174 row-positions per ten sampler ticks, which is a
    /// list you cannot click. Mutation-checked below by flipping every state and
    /// asserting the sequence is byte-identical — sort the rows by urgency in
    /// `booth_rows` and this fails.
    #[test]
    fn the_fleet_list_groups_by_machine_and_never_reorders() {
        let calm = [
            agent(1, "claude", AgentState::Idle),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Idle),
            agent(4, "gemini", AgentState::Idle),
        ];
        let all = booth_fleet(&calm);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let open = Folds::default();
        let before = shape(&booth_rows(&spaces, &ms, &open, &Arrange::default()));
        assert_eq!(
            before,
            vec![
                "machine:local",
                "space:butai",
                "agent:claude:0",
                "agent:codex:1",
                "space:caliper",
                "agent:aider:2",
                // Open, empty, and on the list anyway — the whole reason the
                // rows come from the projects rather than from the agents.
                "space:notes",
                "machine:gpu-box",
                "space:diffusion",
                "agent:gemini:3",
            ]
        );

        // Same agents, every one of them now in a different state — including
        // the two that a sort would drag to the top.
        let stirred = [
            agent(1, "claude", AgentState::Exited),
            agent(2, "codex", AgentState::Waiting),
            agent(3, "aider", AgentState::Working),
            agent(4, "gemini", AgentState::Waiting),
        ];
        let all2 = booth_fleet(&stirred);
        let ms2 = machines(&sys, &all2);
        let spaces2 = booth_spaces(&all2);
        assert_eq!(
            shape(&booth_rows(&spaces2, &ms2, &open, &Arrange::default())),
            before,
            "state changed the order"
        );
    }

    /// Remembered machines land in whatever order their ssh links come up, so
    /// the daemon index is a race and the page must not read it. The same three
    /// machines connected in two orders draw the same fleet: `local` first,
    /// then by name.
    #[test]
    fn the_fleet_orders_machines_by_name_not_by_who_answered_first() {
        let sys = SysDto::default();
        // One waiting agent per machine, named after it, so a row says which
        // machine it came from.
        let agents = [
            agent(1, "local", AgentState::Waiting),
            agent(2, "alpha", AgentState::Waiting),
            agent(3, "zeta", AgentState::Waiting),
        ];
        let draw = |hosts: [&'static str; 3]| {
            let all: Vec<AllAgentRow<'_>> = hosts
                .iter()
                .enumerate()
                .map(|(d, h)| AllAgentRow {
                    workspace: "proj",
                    workspace_id: SessionId(1),
                    agent: agents.iter().find(|a| a.title == *h).unwrap(),
                    host: (*h != "local").then_some(*h),
                    daemon: d,
                })
                .collect();
            let ms: Vec<MachineRow<'_>> = hosts
                .iter()
                .map(|label| MachineRow { label, sys: &sys, agents: 1, live: true })
                .collect();
            let spaces: Vec<SpaceRow<'_>> = (0..3)
                .map(|d| SpaceRow {
                    name: "proj",
                    cwd: "/proj",
                    id: SessionId(1),
                    daemon: d,
                    agents: &all[d..d + 1],
                    first: d,
                    preferred: None,
                    tab: d,
                    checkout: None,
                    changes: 0,
                })
                .collect();
            // An agent row's fleet index differs between the two orders by
            // design, so only its name is compared.
            let rows: Vec<String> =
                shape(&booth_rows(&spaces, &ms, &Folds::default(), &Arrange::default()))
                    .into_iter()
                    .map(|r| match r.strip_prefix("agent:") {
                        Some(rest) => format!("agent:{}", rest.split(':').next().unwrap()),
                        None => r,
                    })
                    .collect();
            rows
        };
        let rows = draw(["local", "zeta", "alpha"]);
        assert_eq!(
            rows,
            vec![
                "machine:local",
                "space:proj",
                "agent:local",
                "machine:alpha",
                "space:proj",
                "agent:alpha",
                "machine:zeta",
                "space:proj",
                "agent:zeta",
            ]
        );
        assert_eq!(draw(["local", "alpha", "zeta"]), rows, "connection order leaked in");
    }

    /// What the rows say, as one string apiece — the shape both order tests and
    /// both fold tests compare.
    fn shape(rows: &[BoothRow<'_>]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                BoothRow::Machine { label, .. } => format!("machine:{label}"),
                BoothRow::Space { space, tree: false, .. } => format!("space:{}", space.name),
                BoothRow::Space { space, .. } => format!("tree:{}", space.tree_name()),
                BoothRow::Project { trees, .. } => format!("project:{trees}"),
                BoothRow::Closed { count, .. } => format!("closed:{count}"),
                BoothRow::Agent { row, sel, .. } => format!("agent:{}:{sel}", row.agent.title),
            })
            .collect()
    }

    fn checkout(branch: &str, closed: usize) -> CheckoutDto {
        CheckoutDto {
            key: "/code/butai/.git".into(),
            project: "butai".into(),
            is_main: branch == "main",
            branch: Some(branch.into()),
            head: "d6f5858".into(),
            ahead: 0,
            closed: (0..closed)
                .map(|i| butai_protocol::api::ClosedWorktreeDto {
                    path: format!("/code/butai-{i}"),
                    branch: None,
                })
                .collect(),
        }
    }

    /// Two checkouts of one repository are one project with a row for each; one
    /// is a plain project, which says how many more are on disk.
    #[test]
    fn worktrees_are_a_layer_only_once_a_second_one_is_open() {
        let sys = SysDto::default();
        let agents = [
            agent(1, "one", AgentState::Idle),
            agent(2, "two", AgentState::Waiting),
            agent(3, "three", AgentState::Idle),
        ];
        let all: Vec<AllAgentRow<'_>> = agents
            .iter()
            .enumerate()
            .map(|(i, agent)| AllAgentRow {
                workspace: "w",
                workspace_id: SessionId(i as u64 + 1),
                agent,
                host: None,
                daemon: 0,
            })
            .collect();
        let ms = &machines(&sys, &all)[..1];
        let (main, fold) = (checkout("main", 2), checkout("fold", 2));
        // The worktree was opened first and `notes` between them: the project
        // stands where its first checkout was, with the main one on top.
        let space = |i: usize, name, checkout| SpaceRow {
            name,
            cwd: name,
            id: SessionId(i as u64 + 1),
            daemon: 0,
            agents: &all[i..i + 1],
            first: i,
            preferred: None,
            tab: i,
            checkout,
            changes: 0,
        };
        let spaces = [
            space(0, "butai-fold", Some(&fold)),
            space(1, "notes", None),
            space(2, "butai", Some(&main)),
        ];
        let mut folds = Folds::default();
        let mut arrange = Arrange::default();
        let rows = booth_rows(&spaces, ms, &folds, &arrange);
        let machine = shape(&rows)[0].clone();
        assert_eq!(
            shape(&rows)[1..],
            [
                "project:2",
                "tree:main",
                "agent:three:2",
                "tree:fold",
                "agent:one:0",
                "closed:2",
                "space:notes",
                "agent:two:1",
            ]
        );
        assert_eq!(
            fleet_spines(&rows)[1..],
            ["├─", "│ ├─", "│ │ └─", "│ ├─", "│ │ └─", "│ └─", "└─", "  └─"]
        );

        // `J` takes the whole project past `notes`, and only that.
        arrange.order = FleetOrder::Custom;
        arrange.custom = Ranking::of(&rows, ms);
        assert!(!arrange.custom.nudge(&rows[2], ms, 1), "the main checkout stays first");
        assert!(!arrange.custom.nudge(&rows[4], ms, 1), "a worktree left its project");
        assert!(arrange.custom.nudge(&rows[1], ms, 1));
        assert_eq!(shape(&booth_rows(&spaces, ms, &folds, &arrange))[1], "space:notes");

        folds.toggle_project(ms[0].label, &main.key);
        let rows = booth_rows(&spaces, ms, &folds, &Arrange::default());
        assert_eq!(shape(&rows)[1..], ["project:2", "space:notes", "agent:two:1"]);

        // Close the worktree and it is the row it was before there was one, and
        // folding it takes the line about the others along.
        let alone = [space(2, "butai", Some(&main))];
        let mut folds = Folds::default();
        let rows = booth_rows(&alone, ms, &folds, &Arrange::default());
        assert_eq!(shape(&rows), [machine.as_str(), "space:butai", "agent:three:2", "closed:2"]);
        folds.toggle_space(ms[0].label, "butai");
        let rows = booth_rows(&alone, ms, &folds, &Arrange::default());
        assert_eq!(shape(&rows), [machine.as_str(), "space:butai"]);
    }

    /// The fleet list moves only when the cursor comes within the margin of an
    /// edge. Walking back up from the bottom moves the cursor, not the list —
    /// derived from the cursor alone, the list slid under a cursor stuck on its
    /// last line.
    #[test]
    fn the_fleet_list_moves_only_when_the_cursor_nears_an_edge() {
        let (h, len) = (8, 20);
        // Down to two rows short of the bottom: the list has not moved yet.
        assert_eq!(fleet_first(0, 5, h, len), 0);
        // One more: the list moves by exactly one, keeping two rows below.
        assert_eq!(fleet_first(0, 6, h, len), 1);
        // Back up inside the window: the list stays where it is.
        assert_eq!(fleet_first(1, 4, h, len), 1);
        assert_eq!(fleet_first(1, 3, h, len), 1);
        // Within two of the top: it follows the cursor up.
        assert_eq!(fleet_first(1, 2, h, len), 0);
        // The ends of the list need no margin past them.
        assert_eq!(fleet_first(0, 0, h, len), 0);
        assert_eq!(fleet_first(12, 19, h, len), 12);
        // A list folded shorter than where it was scrolled to comes back.
        assert_eq!(fleet_top(15, h, 10), 2);
        // A list that fits does not scroll.
        assert_eq!(fleet_first(3, 2, h, 4), 0);
        assert_eq!(fleet_top(3, h, 4), 0);
    }

    /// The scrollbar is a map of the whole list: a cell is red where a row in
    /// its slice is asking, blue where one has news, and a press on it lands on
    /// that row — including the rows scrolled out of view, which is what the
    /// tray used to copy upward to show.
    #[test]
    fn the_scrollbar_maps_where_the_news_is() {
        // Twenty agents in one project, so the list is far longer than a short
        // column: one asking near the top, one new near the bottom.
        let mut agents: Vec<AgentDto> =
            (0..20).map(|i| agent(i, &format!("a{i}"), AgentState::Idle)).collect();
        agents[2].state = AgentState::Waiting;
        agents[17] = unread_agent(17, "a17", None);
        let all = fleet_of(&agents);
        let sys = SysDto::default();
        let ms = vec![MachineRow { label: "local", sys: &sys, agents: 20, live: true }];
        let spaces = vec![SpaceRow {
            name: "butai",
            cwd: "/butai",
            id: SessionId(1),
            daemon: 0,
            agents: &all,
            first: 0,
            preferred: None,
            tab: 0,
            checkout: None,
            changes: 0,
        }];
        let rows = booth_rows(&spaces, &ms, &Folds::default(), &Arrange::default());
        let view = View { page: Page::Booth, ..Default::default() };
        let c = booth_columns_of(160, &page_geom(160, 12, &view), &view);
        let map = fleet_map(&c, &rows, 0).expect("22 rows do not fit the column");
        assert_eq!(map.len(), c.fleet_rows.height as usize, "one cell per row of track");
        let ask = map.iter().find(|m| m.news == FleetNews::Ask).expect("the waiting agent");
        assert_eq!(ask.target, 4, "machine, project, then a0 a1 a2: a2 is row 4");
        let new = map.iter().find(|m| m.news == FleetNews::New).expect("the unread agent");
        assert_eq!(new.target, 19, "a17 is row 19");
        assert!(!new.shown, "the news below the window is on the map all the same");
        assert!(map[0].shown, "the window starts at the top");
        // Folding the project keeps its news on the map, on the project's row.
        let mut folds = Folds::default();
        folds.toggle_space("local", "/butai");
        let folded = booth_rows(&spaces, &ms, &folds, &Arrange::default());
        assert!(fleet_map(&c, &folded, 0).is_none(), "two rows fit; there is no bar");
        assert_eq!(row_news(&folded[1]), FleetNews::Ask, "a fold hid the question");
    }

    /// A project header does not duplicate the status marks of its chat rows.
    #[test]
    fn a_folded_row_keeps_controls_instead_of_copying_chat_statuses() {
        let agents = [
            agent(1, "claude", AgentState::Finished),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Working),
            agent(4, "gemini", AgentState::Waiting),
        ];
        let all = booth_fleet(&agents);
        let spaces = booth_spaces(&all);
        let butai = spaces[0]; // two agents, prefers `claude`
        let notes = spaces[2]; // none, prefers `codex`

        let wide = LRect::new(0, 0, 28, 1);
        let l = space_layout(wide, &butai, true, false);
        assert_eq!(l.content, None, "chat status leaked onto the project header");
        assert!(l.open.is_some(), "a folded workspace still needs an open button");
        assert!(l.add.is_some(), "a folded workspace still needs an add button");

        // An empty project says so in the same cells, and the word is dropped
        // whole rather than cut — half of it reads as a row still loading.
        let l = space_layout(LRect::new(0, 0, 40, 1), &notes, false, false);
        let (x, e) = l.content.expect("`no agents` fits at 28");
        assert_eq!(e - x, FLEET_NO_AGENTS.len() as u16);
        let l = space_layout(LRect::new(0, 0, 16, 1), &notes, false, false);
        assert_eq!(l.content, None, "it does not fit, so it is not drawn at all");

        // An unfolded project with agents shows neither: its agents are rows.
        assert_eq!(space_layout(wide, &butai, false, false).content, None);
    }

    /// `✕` is drawn on the cursor's row and nowhere else.
    ///
    /// The tab bar's rule for its own `[x]`, and for the same reason: this one
    /// ends a workspace and everything running in it, so a press that lands on
    /// it has to be a press that aimed at it.
    #[test]
    fn the_close_button_is_only_on_the_row_the_cursor_is_on() {
        let agents = [
            agent(1, "claude", AgentState::Finished),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Working),
            agent(4, "gemini", AgentState::Waiting),
        ];
        let all = booth_fleet(&agents);
        let butai = booth_spaces(&all)[0];
        let wide = LRect::new(0, 0, 34, 1);

        assert_eq!(space_layout(wide, &butai, false, false).close, None, "not the cursor's row");
        let on = space_layout(wide, &butai, false, true);
        let (x, e) = on.close.expect("the cursor's row has one");
        assert_eq!(e - x, FLEET_CLOSE_LABEL.width() as u16);
        assert_eq!(e, wide.x + wide.width, "hard against the right edge");

        // The buttons are in fixed columns, so the cursor arriving moves none
        // of them: `✕` takes a cell that is empty on every other row.
        let off = space_layout(wide, &butai, false, false);
        assert_eq!(on.add, off.add, "the start button moved when the cursor came");
        assert_eq!(on.open, off.open, "the open button moved when the cursor came");
        assert_eq!(on.name, off.name, "the name changed width when the cursor came");
        assert_eq!(on.add.as_ref().map(|(_, s)| s.as_str()), Some(FLEET_ADD_LABEL));
        // The narrowest BOOTH fleet column still has all three.
        let tight = space_layout(LRect::new(0, 0, 20, 1), &butai, false, true);
        assert!(tight.open.is_some() && tight.add.is_some() && tight.close.is_some());

        // Below that the row is all name, and the keys are the route.
        let cramped = space_layout(LRect::new(0, 0, 16, 1), &butai, false, true);
        assert_eq!((cramped.close, cramped.add, cramped.open), (None, None, None));

        // Project headers never copy a child chat's state.
        let caliper = booth_spaces(&all)[1];
        for cursor in [false, true] {
            assert_eq!(space_layout(wide, &caliper, true, cursor).content, None, "{cursor}");
        }
    }

    /// A fold takes a group's children out of the list and moves nothing else.
    ///
    /// That is the whole safety property: the order is a pure function of
    /// identity, and folding must be a *filter* over it rather than a second
    /// ordering. Mutation-checked by the last assertion — rebuild the unfolded
    /// list and it is byte-identical to the one before any of this.
    #[test]
    fn folding_removes_rows_and_reorders_nothing() {
        let agents = [
            agent(1, "claude", AgentState::Idle),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Idle),
            agent(4, "gemini", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let mut folds = Folds::default();
        let open = shape(&booth_rows(&spaces, &ms, &folds, &Arrange::default()));

        // One project. Its agents go; every other row stays where it was.
        folds.toggle_space("local", "/butai");
        let one = shape(&booth_rows(&spaces, &ms, &folds, &Arrange::default()));
        assert_eq!(
            one,
            vec![
                "machine:local",
                "space:butai",
                "space:caliper",
                "agent:aider:2",
                "space:notes",
                "machine:gpu-box",
                "space:diffusion",
                "agent:gemini:3",
            ]
        );

        // The same id on the other machine is a different project, and folding
        // one must not fold the other. This is why a fold key is a machine and
        // an id rather than an id alone.
        assert!(one.contains(&"agent:gemini:3".to_string()), "folded across machines: {one:?}");

        // A machine takes its projects with it.
        folds.toggle_machine("local");
        assert_eq!(
            shape(&booth_rows(&spaces, &ms, &folds, &Arrange::default())),
            vec!["machine:local", "machine:gpu-box", "space:diffusion", "agent:gemini:3"]
        );

        // And unfolding is exactly the inverse.
        folds.toggle_machine("local");
        folds.toggle_space("local", "/butai");
        assert_eq!(
            shape(&booth_rows(&spaces, &ms, &folds, &Arrange::default())),
            open,
            "unfolding did not restore"
        );
    }

    /// `Z` folds every project and leaves the machines open — the index view.
    ///
    /// Folding the machines too would hide the projects the key exists to show
    /// you, and it is the second press that has to be right as well: the DIFF
    /// page's rule is "whichever leaves more visible", so a half-folded fleet
    /// folds the rest rather than opening what is already shut.
    #[test]
    fn fold_all_leaves_an_index_of_every_machine_and_project() {
        let agents = [
            agent(1, "claude", AgentState::Idle),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Idle),
            agent(4, "gemini", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let keys = booth_space_keys(&spaces, &ms);

        let mut folds = Folds::default();
        folds.toggle_all_spaces(&keys);
        let index = shape(&booth_rows(&spaces, &ms, &folds, &Arrange::default()));
        assert_eq!(
            index,
            vec![
                "machine:local",
                "space:butai",
                "space:caliper",
                "space:notes",
                "machine:gpu-box",
                "space:diffusion",
            ],
            "Z should leave every machine and every project, and no agents"
        );

        // Pressing it again opens everything.
        folds.toggle_all_spaces(&keys);
        assert!(
            shape(&booth_rows(&spaces, &ms, &folds, &Arrange::default()))
                .iter()
                .any(|r| r.starts_with("agent:")),
            "a second Z should open the fleet back up"
        );

        // From half-folded it folds the rest, rather than opening the one shut
        // project — more of the fleet ends up visible either way, and this is
        // the direction that gets you the index in one press.
        folds.toggle_space("local", "/butai");
        folds.toggle_all_spaces(&keys);
        assert_eq!(shape(&booth_rows(&spaces, &ms, &folds, &Arrange::default())), index);
    }

    #[test]
    fn fleet_spines_end_at_visible_siblings_and_survive_folding() {
        let agents = [
            agent(1, "claude", AgentState::Idle),
            agent(2, "codex", AgentState::Working),
            agent(3, "aider", AgentState::Idle),
            agent(4, "gemini", AgentState::Waiting),
        ];
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let machines = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let mut folds = Folds::default();
        let rows = booth_rows(&spaces, &machines, &folds, &Arrange::default());
        assert_eq!(
            fleet_spines(&rows),
            ["", "├─", "│ ├─", "│ └─", "├─", "│ └─", "└─", "", "└─", "  └─"]
        );
        folds.toggle_space("local", "/butai");
        let rows = booth_rows(&spaces, &machines, &folds, &Arrange::default());
        assert_eq!(fleet_spines(&rows), ["", "├─", "├─", "│ └─", "└─", "", "└─", "  └─"]);
        folds.toggle_machine("local");
        let rows = booth_rows(&spaces, &machines, &folds, &Arrange::default());
        assert_eq!(fleet_spines(&rows), ["", "", "└─", "  └─"]);
    }

    /// A project row previews the agent in it that most needs you, and an empty
    /// one previews nothing.
    ///
    /// This is what makes walking the fleet a fly-over of each project rather
    /// than a cursor that keeps pointing the pane somewhere it has left.
    #[test]
    fn a_project_row_previews_the_agent_that_most_needs_you() {
        let agents = [
            agent(1, "claude", AgentState::Idle),
            // Second in the project, and the one that is asking.
            agent(2, "codex", AgentState::Waiting),
            agent(3, "aider", AgentState::Working),
            agent(4, "gemini", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let rows = booth_rows(&spaces, &ms, &Folds::default(), &Arrange::default());

        let row_of = |name: &str| {
            rows.iter().position(|r| shape(std::slice::from_ref(r))[0] == name).expect(name)
        };
        assert_eq!(booth_preview(&rows, row_of("space:butai")), Some(1), "codex is the one asking");
        assert_eq!(booth_preview(&rows, row_of("agent:claude:0")), Some(0), "an agent is itself");
        assert_eq!(booth_preview(&rows, row_of("space:notes")), None, "nothing to preview");
        assert_eq!(
            booth_preview(&rows, row_of("machine:local")),
            None,
            "a machine is not a screen"
        );

        // The cursor's own reading is stricter: `x` and the row menu act on an
        // agent, and a project row is not one however good its preview is.
        assert_eq!(booth_selected(&rows, row_of("space:butai")), None);
        assert_eq!(booth_selected(&rows, row_of("agent:codex:1")), Some(1));
    }

    /// A summary row gives up its fields outward-in, and never the reading.
    ///
    /// Both orders here were wrong first. A fixed six-cell meter vanished at 23
    /// columns — an ordinary width — and making it elastic then took the agent
    /// count's cells instead, which is the wrong trade: the meter is the reading
    /// drawn a second way and the count appears nowhere else on the page.
    #[test]
    fn a_compute_row_drops_the_meter_before_the_count_and_the_reading_last() {
        let sys =
            SysDto { cpu_pct: 41.0, ram_used_gb: 19.0, ram_total_gb: 32.0, ..Default::default() };
        let m = MachineRow { label: "gpu-box", sys: &sys, agents: 3, live: true };
        let view = View::default();
        let theme = Theme::default();

        fn summary<'a>(m: &MachineRow<'a>, view: &View, theme: &Theme) -> Summary<'a> {
            machine_summary(m, false, machine_value(m, None, view, theme), 0, theme)
        }
        let row = |w: u16| {
            let mut b = buf(w, 1);
            draw_compute_summary(
                &mut b,
                LRect::new(0, 0, w, 1),
                0,
                &summary(&m, &view, &theme),
                &view,
                &theme,
            );
            text_of(&b, 0).trim_end().to_string()
        };

        // Wide: everything, and the meter stretches to its cap.
        let wide = row(34);
        assert!(wide.contains("RAM  59%"), "{wide:?}");
        assert!(wide.contains('3'), "the agent count: {wide:?}");
        assert_eq!(wide.matches('█').count(), 5, "59% of eight cells: {wide:?}");

        // Narrow: the meter shrinks rather than going, and the count stays.
        let narrow = row(23);
        assert!(narrow.contains("RAM  59%") && narrow.contains('3'), "{narrow:?}");
        assert!(narrow.contains('█'), "the meter shrank to nothing: {narrow:?}");

        // Narrower still: the meter goes before the count does…
        let tight = row(19);
        assert!(tight.contains("RAM  59%"), "{tight:?}");
        assert!(!tight.contains('█'), "the meter should have gone: {tight:?}");
        assert!(tight.contains('3'), "the count outlives the meter: {tight:?}");

        // …and the reading outlives everything, because a row that cannot say
        // how loaded a machine is has no reason to exist.
        assert!(row(14).contains("59%"), "{:?}", row(14));

        // A machine that is away draws no meter at all: its gauges would go on
        // animating from telemetry nobody is taking, and a moving trace is a
        // strong claim to be alive.
        let gone = MachineRow { live: false, ..m };
        let mut b = buf(34, 1);
        draw_compute_summary(
            &mut b,
            LRect::new(0, 0, 34, 1),
            0,
            &summary(&gone, &view, &theme),
            &view,
            &theme,
        );
        let text = text_of(&b, 0);
        assert!(text.contains("away") && !text.contains('█'), "{text:?}");
    }

    /// COMPUTE names the *worst* reading on a machine, not the CPU.
    ///
    /// A box at 30% CPU with a full root filesystem is in trouble and its CPU
    /// number says it is fine. Mutation-checked by every arm: take away the
    /// comparison and each of these reports `CPU`.
    #[test]
    fn machine_pressure_names_whichever_resource_is_worst() {
        let disks = DiskSelect::Mode(DiskMode::Auto);
        let base =
            SysDto { cpu_pct: 30.0, ram_used_gb: 4.0, ram_total_gb: 32.0, ..Default::default() };

        let p = machine_pressure(&base, &disks);
        assert_eq!((p.label, p.pct as u32), ("CPU", 30), "nothing else is close");

        let hot_ram = SysDto { ram_used_gb: 30.0, ..base.clone() };
        assert_eq!(machine_pressure(&hot_ram, &disks).label, "RAM");

        let full = DiskDto {
            mount: "/".into(),
            source: "/dev/nvme0n1p2".into(),
            fstype: "ext4".into(),
            kind: DiskKind::Local,
            used_gb: 96.0,
            total_gb: 100.0,
            stale: false,
        };
        let full_disk = SysDto { disks: vec![full], ..base.clone() };
        let p = machine_pressure(&full_disk, &disks);
        assert_eq!((p.label, p.pct as u32), ("DSK", 96));

        // A GPU contributes the worse of its two ways of being unavailable.
        let busy_gpu = SysDto {
            gpus: vec![butai_protocol::api::GpuDto {
                pct: 5.0,
                mem_used_gb: 23.0,
                mem_total_gb: 24.0,
                hist: Vec::new(),
                name: String::new(),
                temp_c: None,
                power_w: None,
            }],
            ..base.clone()
        };
        assert_eq!(machine_pressure(&busy_gpu, &disks).label, "GPU", "full memory is unavailable");

        // A machine that reports no RAM has not run out of it.
        let empty =
            SysDto { cpu_pct: 1.0, ram_used_gb: 0.0, ram_total_gb: 0.0, ..Default::default() };
        assert_eq!(machine_pressure(&empty, &disks).label, "CPU");

        // **And the same machine under the config that actually ships.**
        // Every arm above asks `DiskMode::Auto`, which watches `/` alone — the
        // default is `All`, which watches the three largest local filesystems,
        // and that is the difference the pinning bug lived in. A 96%-full root
        // is still the answer under either.
        let p = machine_pressure(&full_disk, &DiskSelect::default());
        assert_eq!((p.label, p.pct as u32), ("DSK", 96));
    }

    /// A disk is only allowed to be the headline once it is an *emergency*.
    ///
    /// The column's question is which of these machines is busy, and the four
    /// readings do not answer it in the same tense: CPU, RAM and GPU are rates
    /// that come back down, and fullness is a level that does not. Taking the
    /// plain maximum let the level win forever — under the shipping
    /// `disks = "all"` a 3.6 TB media drive that has been 90% full for a year
    /// held every row of the column at `DSK 90%` in danger red while the CPUs
    /// idled. Reported as the compute column reading high, and it was.
    #[test]
    fn a_disk_is_the_headline_only_once_it_is_an_emergency() {
        // What ships, and the shape that broke: three real disks, largest
        // first, exactly as the daemon sends them.
        let disks = DiskSelect::default();
        let disk = |mount: &str, used: f32, total: f32, stale: bool| DiskDto {
            mount: mount.into(),
            source: format!("/dev/{}", mount.replace('/', "-")),
            fstype: "ext4".into(),
            kind: DiskKind::Local,
            used_gb: used,
            total_gb: total,
            stale,
        };
        // The CPU above the RAM so the *rate* the headline names is a settled
        // fact of the fixture rather than a coincidence of two small numbers.
        let idle = |media: DiskDto| SysDto {
            cpu_pct: 12.0,
            ram_used_gb: 3.0,
            ram_total_gb: 32.0,
            disks: vec![media, disk("/", 64.0, 215.0, false)],
            ..Default::default()
        };

        // 85% is where `load_role` starts painting red, and it is exactly the
        // band a well-used media drive lives in permanently. An idle machine
        // reads as idle.
        let p = machine_pressure(&idle(disk("/media/archive", 3117.0, 3667.0, false)), &disks);
        assert_eq!(p.label, "CPU", "a full-ish disk is not a busy machine");
        assert_ne!(load_role(p.pct), Role::Danger, "…and nothing is on fire");

        // 95% is: ext4 keeps 5% back for root, so this is where ordinary writes
        // start failing rather than where they are getting close.
        let p = machine_pressure(&idle(disk("/media/archive", 3484.0, 3667.0, false)), &disks);
        assert_eq!((p.label, p.pct as u32), ("DSK", 95), "an emergency still outranks a rate");
        assert_eq!(load_role(p.pct), Role::Danger);

        // A mount nobody has heard from is news about the clock, not about the
        // disk — the judgement `draw_system` already makes when it draws a
        // stale reading faint instead of in the colour it earned. A hung NFS
        // export must not paint a working machine as an emergency.
        let p = machine_pressure(&idle(disk("/mnt/nas", 3630.0, 3667.0, true)), &disks);
        assert_eq!(p.label, "CPU", "a stale 99% is an old answer, not an alarm");

        // …and it must not take the real emergency down with it. The stale
        // mount above was also the *fullest*, which is how it used to veto the
        // rule outright: `machine_read` took the maximum across every selected
        // mount, `pressure` discarded the winner for being stale, and the mount
        // that was actually out of space was never asked. Under the shipping
        // `disks = "all"` that is a hung NFS export next to a full root
        // filesystem — the exact case the rule exists for — headlined `CPU 12%`
        // while `/` had six gigabytes left.
        let cramped = SysDto {
            cpu_pct: 12.0,
            ram_used_gb: 3.0,
            ram_total_gb: 32.0,
            disks: vec![disk("/mnt/nas", 3630.0, 3667.0, true), disk("/", 209.0, 215.0, false)],
            ..Default::default()
        };
        let p = machine_pressure(&cramped, &disks);
        assert_eq!((p.label, p.pct as u32), ("DSK", 97), "the stale mount vetoed the live one");
        // The shared reading selects the live disk, even when a larger stale
        // mount appears first. Expanded SYSTEM still owns per-mount detail.
        let read = machine_read(&cramped, &disks);
        assert_eq!(read.disk.unwrap().idx, 1);
        let nas_only =
            SysDto { disks: vec![disk("/mnt/nas", 3630.0, 3667.0, true)], ..Default::default() };
        assert_eq!(machine_pressure(&nas_only, &disks).label, "CPU");

        // The rates still win when they are worse, which is the strict `>` that
        // stops the label flickering between two equally true readings.
        let busy = SysDto { cpu_pct: 98.0, ..idle(disk("/media/archive", 3520.0, 3667.0, false)) };
        assert_eq!(machine_pressure(&busy, &disks).label, "CPU");
    }

    /// **Every row of COMPUTE belongs to the machine drawn on it, at every
    /// scroll position.**
    ///
    /// There was no test at all for this pair, and they had already drifted:
    /// `draw_compute` advanced `y` by `1 + draw_system(..) + 1` — what the
    /// renderer *had* used — while `booth_compute_machine_at` walked
    /// `compute_machine_h`, what it *would* use. Those are the same number only
    /// while nothing clips, so a stack cut off at the foot of the column put
    /// every machine below it one row away from where the pointer thought it
    /// was. `draw_compute` takes its step from `compute_machine_h` now, and
    /// this is what says the two are one arithmetic rather than two that agree.
    ///
    /// Walked with an expanded machine, an away machine and a plain one in the
    /// list, because the three have three different heights — and away is the
    /// only one with no block at all, which is exactly the case an `h` computed
    /// twice gets wrong.
    #[test]
    fn every_row_of_the_compute_column_names_the_machine_drawn_on_it() {
        let plain =
            SysDto { cpu_pct: 12.0, ram_used_gb: 4.0, ram_total_gb: 16.0, ..Default::default() };
        let workstation = SysDto {
            cpu_pct: 61.0,
            ram_used_gb: 19.0,
            ram_total_gb: 32.0,
            disks: vec![DiskDto {
                mount: "/media/fast".into(),
                source: "/dev/sda1".into(),
                fstype: "ext4".into(),
                kind: DiskKind::Local,
                used_gb: 853.0,
                total_gb: 916.0,
                stale: false,
            }],
            gpus: vec![butai_protocol::api::GpuDto {
                pct: 34.0,
                mem_used_gb: 4.0,
                mem_total_gb: 24.0,
                hist: Vec::new(),
                name: "RTX 4070".into(),
                temp_c: None,
                power_w: None,
            }],
            ..Default::default()
        };
        let ms = [
            MachineRow { label: "local", sys: &workstation, agents: 3, live: true },
            MachineRow { label: "gpu-box", sys: &workstation, agents: 1, live: true },
            // No block: its readings are the last it sent, so the summary is
            // the whole of it and the machine after it starts a row earlier
            // than every other one here would predict.
            MachineRow { label: "attic", sys: &plain, agents: 0, live: false },
            MachineRow { label: "shed", sys: &plain, agents: 2, live: true },
        ];

        // Wide enough for the column to reach its 36-cell cap, so a name is a
        // name rather than the marquee's slice of one.
        let base = View { page: Page::Booth, ..Default::default() };
        let geom = page_geom(160, 30, &base);
        let c = booth_columns(booth_area(160, &geom));
        let column = c.compute_rows;
        // The list's part of the column, under the cluster block.
        let area = cluster::compute_layout(column, &ms, &base).machines;
        assert!(area.y > column.y, "four machines are a cluster");
        let bottom = area.y + area.height;

        for scroll in 0..ms.len() {
            let mut view = base.clone();
            view.booth_compute_scroll = scroll;
            // One open, so the walk crosses a block of one height into a stack
            // of another.
            view.folds.toggle_expanded("gpu-box");
            let mut b = buf(160, 30);
            draw_compute(&mut b, column, &ms, &view, &Theme::default());
            // Only this column's cells: `local` is a fleet heading too, and a
            // whole-row read would find it there.
            let col = |y: u16| -> String {
                (area.x..area.x + area.width)
                    .filter_map(|x| b.cell((x, y)).map(|cell| cell.symbol().to_string()))
                    .collect()
            };

            // In the order the column draws them, which is by name; the hit
            // test still answers with the machine's own index.
            let mut top = area.y;
            for i in booth_machine_order(&ms).into_iter().skip(scroll) {
                let m = &ms[i];
                if top >= bottom {
                    break;
                }
                let head = col(top);
                assert!(head.contains(m.label), "scroll {scroll}: row {top} is {head:?}");
                assert!(head.starts_with('>') || head.starts_with('v'), "{head:?}");
                for y in top..(top + compute_machine_h(m, &view)).min(bottom) {
                    assert_eq!(
                        booth_compute_machine_at(&c, &ms, &view, area.x + 1, y),
                        Some(i),
                        "scroll {scroll}: row {y} was drawn for `{}`",
                        m.label
                    );
                }
                top += compute_machine_h(m, &view);
            }
            // Past the last machine is nobody's, which is what keeps a press on
            // an empty column from folding whatever happens to be last.
            for y in top.min(bottom)..bottom {
                assert_eq!(booth_compute_machine_at(&c, &ms, &view, area.x + 1, y), None);
                assert_eq!(col(y).trim(), "", "scroll {scroll}: row {y} should be empty");
            }
        }

        // A short column clips at a machine boundary; blank space below the
        // last summary never belongs to that machine.
        let collapsed = View { page: Page::Booth, ..Default::default() };
        for machine in &ms {
            assert_eq!(compute_machine_h(machine, &collapsed), 1);
        }
        let mut away = collapsed.clone();
        away.folds.toggle_expanded("attic");
        assert_eq!(compute_machine_h(&ms[2], &away), 1, "away telemetry stays hidden");
        for height in 1..=5 {
            let area = LRect::new(0, 0, 34, height);
            let c = BoothColumns { compute_rows: area, ..c };
            let mut b = buf(34, height);
            draw_compute(&mut b, area, &ms, &collapsed, &Theme::default());
            let order = booth_machine_order(&ms);
            for y in 0..height {
                assert_eq!(
                    booth_compute_machine_at(&c, &ms, &collapsed, 1, y),
                    order.get(y as usize).copied(),
                );
            }
        }
    }

    /// A turn that landed while you were away is news on the scrollbar's map;
    /// the same turn once read is not. This is the whole read/unread
    /// distinction, seen from the surface that answers "what needs me".
    #[test]
    fn unread_news_is_news_until_it_is_read() {
        let mut agents = [
            agent(1, "claude", AgentState::Idle),
            unread_agent(2, "codex", None),
            agent(3, "aider", AgentState::Working),
            // Finished, but already read: your move, and you know it.
            agent(4, "gemini", AgentState::Finished),
        ];
        let news: Vec<FleetNews> = agents.iter().map(agent_news).collect();
        assert_eq!(
            news,
            vec![FleetNews::Nothing, FleetNews::New, FleetNews::Nothing, FleetNews::Nothing],
            "only the unread turn is news"
        );
        // Read it: no news, though the agent is still `Finished`.
        agents[1].unread = false;
        assert_eq!(agent_news(&agents[1]), FleetNews::Nothing, "reading it left the news");
        assert_eq!(agents[1].state, AgentState::Finished, "reading is not a state change");
    }

    /// A blocked agent and an unread crash are the loud kind of news, so a map
    /// cell shared with a finished turn is red; a read crash is history.
    #[test]
    fn a_blocked_agent_and_a_fresh_crash_outrank_a_turn() {
        assert_eq!(agent_news(&agent(5, "blocked", AgentState::Waiting)), FleetNews::Ask);
        assert_eq!(agent_news(&unread_agent(4, "crashed", Some(2))), FleetNews::Ask);
        assert_eq!(agent_news(&unread_agent(1, "landed", None)), FleetNews::New);
        assert_eq!(agent_news(&unread_agent(1, "clean exit", Some(0))), FleetNews::New);
        let read = AgentDto { exited: Some(1), ..agent(1, "dead", AgentState::Exited) };
        assert_eq!(agent_news(&read), FleetNews::Nothing, "a read crash is history, not a queue");
        assert!(FleetNews::Ask > FleetNews::New && FleetNews::New > FleetNews::Nothing);
    }

    /// The three columns exist, add up to the stage, and the middle one is what
    /// the daemon is told to render into.
    #[test]
    fn booth_splits_the_stage_into_three_columns() {
        let booth = View { page: Page::Booth, ..Default::default() };
        let geom = page_geom(160, 40, &booth);
        let band = booth_area(160, &geom);
        let c = booth_columns(band);
        assert!(c.fleet_box.width > 0 && c.compute_box.width > 0);
        // BOOTH takes the rails' columns too, so the band is the whole width.
        assert_eq!(band.width, 160);
        assert_eq!(
            c.fleet_box.width + c.stage_box.width + c.compute_box.width,
            band.width,
            "the columns must tile the band exactly"
        );
        assert_eq!(c.compute_box.right(), band.right());
        // No tray: the list is the whole inside of its box.
        assert_eq!(c.fleet_rows.y, c.fleet_box.y + 1);
        assert_eq!(c.fleet_rows.height, c.fleet_box.height - 2);

        // The pane is measured to the middle column, not the whole stage.
        let view = View { page: Page::Booth, ..Default::default() };
        assert_eq!(stage_rect(160, 40, &view), to_rect(c.stage_inner));
        let work = View { page: Page::Agents, ..Default::default() };
        assert_ne!(stage_rect(160, 40, &work), stage_rect(160, 40, &view));
    }

    /// A terminal too narrow for three columns gives them up rather than
    /// squeezing the pane, the way the rails already do.
    #[test]
    fn booth_gives_up_its_columns_before_it_squeezes_the_pane() {
        let narrow = LRect::new(0, 1, 40, 20);
        let c = booth_columns(narrow);
        assert_eq!(c.fleet_box.width, 0);
        assert_eq!(c.compute_box.width, 0);
        assert_eq!(c.stage_box.width, narrow.width);
    }

    /// `[+]` on the FLEET border opens a folder as a workspace. It is drawn in
    /// the corner, beside the title and never over it, and a box too narrow to
    /// carry both leaves it out rather than letting a press land on text.
    #[test]
    fn the_fleet_border_carries_a_plus_for_a_new_workspace() {
        let agents = [
            agent(1, "claude", AgentState::Idle),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Idle),
            agent(4, "gemini", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let view = View { page: Page::Booth, focus: Focus::AllAgents, ..Default::default() };
        let mut b = buf(160, 40);
        let scene = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };
        draw(&mut b, 160, 40, &scene, &view, &Theme::default());

        let geom = page_geom(160, 40, &view);
        let c = booth_columns(booth_area(160, &geom));
        let (start, end) = fleet_new_span(c.fleet_box).expect("a 160-column fleet has room");
        assert_eq!(end - start, 3);
        let top = text_of(&b, c.fleet_box.y);
        let drawn: String = top.chars().skip(start as usize).take(3).collect();
        assert_eq!(drawn, FLEET_NEW_LABEL, "{top}");
        assert!(top.contains("FLEET (4)"), "the title is still there:\n{top}");

        // The narrowest fleet the layout hands out still fits it.
        assert!(fleet_new_span(LRect::new(0, 1, 22, 10)).is_some());
        assert_eq!(fleet_new_span(LRect::new(0, 1, 12, 10)), None);
    }

    /// The `[?]` sits left of the `[+]` without touching it or the title, and
    /// the card it opens names every key in full, beside the fleet rather than
    /// over it.
    #[test]
    fn the_key_card_names_every_key_beside_the_fleet() {
        for w in [22, 36, 60] {
            let b = LRect::new(0, 1, w, 10);
            let (ks, ke) = fleet_keys_span(b).expect("room for the chip");
            let (ns, _) = fleet_new_span(b).unwrap();
            assert!(ke < ns && ks >= 14, "w={w}: {ks}..{ke} against [+] at {ns}");
        }
        assert_eq!(fleet_keys_span(LRect::new(0, 1, 20, 10)), None);

        let (cols, rows) = (120, 30);
        let mut view = View { page: Page::Booth, focus: Focus::AllAgents, ..Default::default() };
        let g = page_geom(cols, rows, &view);
        assert_eq!(booth_keys_card(cols, &g, &view), None, "closed by default");
        view.booth_keys = true;
        let r = booth_keys_card(cols, &g, &view).expect("a 120x30 stage has room");
        assert!(r.x >= booth_columns_of(cols, &g, &view).fleet_box.right(), "{r:?}");
        let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
        draw_overlay_layer(&mut buf, cols, rows, &view, &Theme::default());
        let lines: Vec<String> = (r.y..r.y + r.height)
            .map(|y| (r.x..r.right()).map(|x| buf.cell((x, y)).unwrap().symbol()).collect())
            .collect();
        for (key, what) in BOOTH_KEYS {
            assert!(
                lines.iter().any(|l| l.contains(&format!("{key:<7}{what}"))),
                "{key} {what} is missing or clipped:\n{}",
                lines.join("\n")
            );
        }
        assert!(lines.iter().any(|l| l.contains("▲ asks") && l.contains("· idle")));
    }

    /// The page draws all three columns: the fleet grouped by machine, the
    /// selected agent's title over the stage, and every connected machine's
    /// telemetry — not only the active tab's.
    #[test]
    fn the_booth_page_draws_the_fleet_the_stage_and_every_machine() {
        let agents = [
            agent(1, "claude", AgentState::Idle),
            agent(2, "codex", AgentState::Waiting),
            agent(3, "aider", AgentState::Working),
            agent(4, "gemini", AgentState::Waiting),
        ];
        let all = booth_fleet(&agents);
        let sys =
            SysDto { cpu_pct: 42.0, ram_used_gb: 8.0, ram_total_gb: 32.0, ..Default::default() };
        let ms = machines(&sys, &all);
        let view = View { page: Page::Booth, focus: Focus::AllAgents, ..Default::default() };
        let mut b = buf(160, 40);
        let spaces = booth_spaces(&all);
        let scene = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };
        draw(&mut b, 160, 40, &scene, &view, &Theme::default());
        let screen: String = (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");

        assert!(screen.contains("FLEET (4)"), "{screen}");
        // Grouped: both machines and every project, including the empty one.
        for want in ["local", "gpu-box", "butai", "caliper", "diffusion", "notes"] {
            assert!(screen.contains(want), "`{want}` missing from:\n{screen}");
        }
        // A project with nothing in it says so, and still offers to start one.
        assert!(screen.contains("no agents"), "{screen}");
        let notes = screen.lines().find(|r| r.contains("notes")).expect("the notes row");
        assert!(notes.contains('+'), "notes offers to start an agent: {notes:?}");
        // No tray: each waiting agent is drawn once, in its own place, with
        // the icon that says it is asking.
        assert!(!screen.contains("NEEDS YOU"), "{screen}");
        assert_eq!(screen.matches(" ▲ ").count(), 2, "{screen}");
        // The stage names the previewed agent *and* its machine, because two
        // machines may run an agent of the same name one row apart.
        //
        // Row 1 is the `butai` project, and a project previews the agent in it
        // that most needs you — `codex`, which is waiting, rather than `claude`,
        // which is merely first. That is the whole of what a project row means
        // in the middle column.
        let on_project = View { booth_sel: 1, ..view.clone() };
        let mut b2 = buf(160, 40);
        draw(&mut b2, 160, 40, &scene, &on_project, &Theme::default());
        let screen2: String = (0..40).map(|y| text_of(&b2, y)).collect::<Vec<_>>().join("\n");
        assert!(screen2.contains("codex · local:butai"), "{screen2}");
        let c = booth_columns(booth_area(160, &page_geom(160, 40, &on_project)));
        assert_eq!(
            b2.cell((c.fleet_rows.x, c.fleet_rows.y + 3)).map(|cell| cell.bg),
            Some(Theme::default().selection),
            "the codex chat shown on stage is not highlighted"
        );
        let on_stage = View { focus: Focus::Stage, ..on_project };
        draw(&mut b2, 160, 40, &scene, &on_stage, &Theme::default());
        assert_eq!(
            b2.cell((c.fleet_rows.x, c.fleet_rows.y + 3)).map(|cell| cell.bg),
            Some(Theme::default().selection),
            "the previewed chat must stay highlighted while typing"
        );

        // Collapsed COMPUTE gives each machine one headline and keeps resource
        // detail in the existing expanded renderer. The cluster above them is
        // open until it is folded, and has tests of its own.
        let mut view = view.clone();
        view.folds.toggle_cluster();
        let mut b = buf(160, 40);
        draw(&mut b, 160, 40, &scene, &view, &Theme::default());
        let screen: String = (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(screen.contains("COMPUTE"), "{screen}");
        assert!(screen.contains("CPU  42%"), "the worst reading, named:\n{screen}");
        assert!(!screen.contains("8/32G"), "collapsed machines show only a summary:\n{screen}");

        assert!(!screen.contains('⣀'), "collapsed machines do not draw history:\n{screen}");

        // …and a press on a machine puts the whole stack back, through the very
        // renderer the SYSTEM rail uses.
        let mut open = view.clone();
        open.folds.toggle_expanded("local");
        let mut b3 = buf(160, 40);
        draw(&mut b3, 160, 40, &scene, &open, &Theme::default());
        let screen3: String = (0..40).map(|y| text_of(&b3, y)).collect::<Vec<_>>().join("\n");
        assert!(screen3.contains("RAM"), "expanding a machine draws its gauges:\n{screen3}");
        assert!(screen3.contains('⣀'), "…with the history a gauge is for:\n{screen3}");
    }

    /// One interface, `carrier` up and carrying the default route, with the
    /// history the rail autoscales against.
    fn net(name: &str, rx: &[f32], tx: &[f32]) -> NetDto {
        NetDto {
            name: name.into(),
            rx_bps: rx.last().copied().unwrap_or(0.0),
            tx_bps: tx.last().copied().unwrap_or(0.0),
            rx_hist: rx.to_vec(),
            tx_hist: tx.to_vec(),
            kind: NetKind::Wired,
            carrier: true,
            default_route: true,
            speed_mbps: Some(1000),
            driver: Some("r8169".into()),
        }
    }

    /// Draw just the SYSTEM section into a rail-width buffer and hand back the
    /// rows, so a gauge can be read the way it is seen.
    fn system_rows(sys: &SysDto, rows: u16) -> (Vec<String>, Buffer) {
        system_rows_with(sys, rows, &NetSelect::default())
    }

    fn system_rows_with(sys: &SysDto, rows: u16, net: &NetSelect) -> (Vec<String>, Buffer) {
        let mut b = buf(LEFT_W - 2, rows);
        let area = LRect::new(0, 0, LEFT_W - 2, rows);
        let gs = system_gauges(sys, net, &DiskSelect::default());
        draw_system(&mut b, area, sys, &gs, &Theme::default());
        ((0..rows).map(|y| text_of(&b, y)).collect(), b)
    }

    /// One local disk, sized in gigabytes.
    fn disk(mount: &str, used_gb: f32, total_gb: f32) -> DiskDto {
        DiskDto {
            mount: mount.into(),
            source: format!("/dev/{}", mount.trim_start_matches('/').replace('/', "-")),
            fstype: "ext4".into(),
            kind: DiskKind::Local,
            used_gb,
            total_gb,
            stale: false,
        }
    }

    /// The reported bug, pinned. 230 B/s of ssh keepalives and mDNS is not
    /// traffic, and it drew a solid two-row axis indistinguishable from a
    /// saturated link. Both trace rows must now be blank.
    #[test]
    fn an_idle_link_draws_nothing_at_all() {
        let quiet: Vec<f32> = (0..60).map(|i| 180.0 + (i % 7) as f32 * 20.0).collect();
        let sys = SysDto { net: vec![net("eth0", &quiet, &quiet)], ..Default::default() };
        let (rows, _) = system_rows(&sys, 9);
        // Row 4 is the NET head (cpu head+trace, ram head+trace), 5 and 6 its
        // two traces.
        assert!(rows[4].starts_with("NET"), "{rows:?}");
        assert_eq!(inked(&rows[5]), 0, "the download trace should be empty: {:?}", rows[5]);
        assert_eq!(inked(&rows[6]), 0, "the upload trace should be empty: {:?}", rows[6]);
    }

    /// Braille cells in a trace row that actually have a dot lit. U+2800 is a
    /// *blank* braille cell, so a row of them is a row of nothing — and it does
    /// not trim away like whitespace, which is what makes counting necessary.
    fn inked(row: &str) -> usize {
        row.chars().filter(|c| ('\u{2801}'..='\u{28FF}').contains(c)).count()
    }

    /// The other half of the same bug: a real download running under a heavier
    /// upload used to collapse onto the identical baseline dot. Each direction
    /// now gets a row of its own, and the busy one has to show texture the quiet
    /// one does not.
    #[test]
    fn a_download_under_a_bigger_upload_is_still_legible() {
        let rx: Vec<f32> = (0..60).map(|i| 52_000.0 + (i % 5) as f32 * 3_000.0).collect();
        let tx: Vec<f32> = (0..60).map(|i| 420_000.0 + (i % 11) as f32 * 15_000.0).collect();
        let sys = SysDto { net: vec![net("eth0", &rx, &tx)], ..Default::default() };
        let (rows, b) = system_rows(&sys, 9);
        let (dn, up) = (&rows[5], &rows[6]);
        assert!(dn.starts_with('↓') && up.starts_with('↑'), "{rows:?}");
        // Both directions have ink across the whole window — the download is
        // 10% of the shared peak, which is exactly where the old two-level
        // mirror rounded it to nothing and floored it back onto the baseline.
        assert_eq!(inked(dn), LEFT_W as usize - 3, "the download vanished: {dn:?}");
        assert_eq!(inked(up), LEFT_W as usize - 3, "the upload vanished: {up:?}");
        // ... and they are drawn differently, which two dot rows per direction
        // could not manage at this ratio.
        assert_ne!(dn, up, "the two directions came out identical");
        // Direction is also carried by colour, so the pair must not share one.
        let t = Theme::default();
        assert_eq!(b.cell((0, 5)).unwrap().fg, t.info, "the ↓ row is not `info`");
        assert_eq!(b.cell((0, 6)).unwrap().fg, t.accent, "the ↑ row is not `accent`");
        assert_ne!(t.info, t.accent, "the palette cannot tell the directions apart");
    }

    /// The network gauge is three rows and the others are two, so whatever
    /// follows it has to start three rows down. Getting this wrong is what
    /// opened the wrong monitor when the section was indexed by row pairs.
    #[test]
    fn the_net_gauge_is_a_row_taller_than_the_rest() {
        let sys = SysDto {
            gpus: vec![butai_protocol::api::GpuDto {
                pct: 7.0,
                mem_used_gb: 4.0,
                mem_total_gb: 12.0,
                hist: vec![7.0; 60],
                name: "RTX 4070".into(),
                temp_c: Some(48.0),
                power_w: Some(31.0),
            }],
            net: vec![net("eth0", &[9e6; 60], &[2e5; 60])],
            ..Default::default()
        };
        assert_eq!(gauge_height(Gauge::Net(0)), GAUGE_H + 1);
        // cpu 2 + ram 2 + gpu 2 + net 3.
        let gs = system_gauges(&sys, &NetSelect::default(), &DiskSelect::default());
        assert_eq!(system_rows_used(&gs), 9);
        assert_eq!(system_h_wanted(&gs), 10, "plus the separator row");
        let (rows, _) = system_rows(&sys, 12);
        assert!(rows[6].starts_with("NET"), "NET should follow the GPU: {rows:?}");
        assert!(rows[7].starts_with('↓') && rows[8].starts_with('↑'), "{rows:?}");
    }

    /// A section too short for the whole gauge draws none of it, rather than a
    /// label stranded above a missing trace or one direction without the other.
    #[test]
    fn a_gauge_that_does_not_fit_is_not_half_drawn() {
        let sys = SysDto { net: vec![net("eth0", &[9e6; 60], &[2e5; 60])], ..Default::default() };
        // Four rows holds cpu and ram exactly; NET needs three more.
        let (rows, _) = system_rows(&sys, 6);
        assert!(rows[4].is_empty() && rows[5].is_empty(), "NET was half-drawn: {rows:?}");
        let (rows, _) = system_rows(&sys, 7);
        assert!(rows[4].starts_with("NET"), "NET should fit in seven rows: {rows:?}");
    }

    /// The gap this closes: the daemon has published `disks` since it learned to
    /// read the mount table, and no client drew a single one of them.
    ///
    /// One row, because a disk is a level and not a series — so the assertion
    /// that matters is not "there is a DSK row" but "two disks are two rows".
    #[test]
    fn a_disk_is_one_row_naming_its_mount_and_its_capacity() {
        let sys = SysDto {
            disks: vec![disk("/media/fast", 898.7, 915.8), disk("/", 202.0, 215.4)],
            ..Default::default()
        };
        assert_eq!(gauge_height(Gauge::Disk(0)), 1, "a level has no trend to trace");
        let gs = system_gauges(&sys, &NetSelect::default(), &DiskSelect::default());
        // cpu 2 + ram 2 + a row each.
        assert_eq!(system_rows_used(&gs), 6);
        assert_eq!(system_h_wanted(&gs), 7, "plus the separator row");

        let (rows, _) = system_rows(&sys, 8);
        assert!(rows[4].starts_with("DSK "), "the disks follow cpu and ram: {rows:?}");
        assert!(rows[4].contains("/media/fast"), "{rows:?}");
        assert!(rows[4].ends_with("899/916G"), "used/total, right-aligned: {rows:?}");
        assert!(rows[5].starts_with("DSK ") && rows[5].contains('/'), "{rows:?}");
        assert!(rows[5].ends_with("202/215G"), "{rows:?}");
        // The row below the last disk is the section's own padding, not a trace.
        assert!(rows[6].is_empty(), "a disk drew a second row: {rows:?}");
    }

    /// Two things a 26-cell rail forces, in the one row that has to hold both.
    ///
    /// `3564/3667G` is ten cells spent on four digits nobody reads, and
    /// `/media/archive` is a cell longer than the room a mount gets — cut from
    /// the right, as every other identity is, it would read `/media/` and be
    /// indistinguishable from the disk beside it.
    #[test]
    fn a_big_disk_keeps_its_units_and_its_mount_keeps_its_tail() {
        let sys = SysDto {
            disks: vec![
                disk("/media/archive", 3564.4, 3667.4),
                disk("/media/fast-scratch", 100.0, 200.0),
            ],
            ..Default::default()
        };
        let (rows, _) = system_rows(&sys, 7);
        // What `df -h` prints for this filesystem, which is where anyone
        // will go to check it.
        assert!(rows[4].ends_with("3.5/3.6T"), "a 3.6 TiB disk in gigabytes: {rows:?}");
        assert!(rows[4].contains("…/archive"), "the tail is what names it: {rows:?}");
        assert!(rows[5].contains("scratch"), "{rows:?}");
        assert_ne!(
            rows[4].trim_end_matches(|c: char| c.is_ascii_digit() || "./GT".contains(c)),
            rows[5].trim_end_matches(|c: char| c.is_ascii_digit() || "./GT".contains(c)),
            "two mounts under one parent drew the same name: {rows:?}"
        );
    }

    /// The rail is not `df`. A docker host's mount table is mostly image layers
    /// and a workstation's is mostly tmpfs, and neither is a disk that fills.
    #[test]
    fn a_docker_host_draws_its_disks_and_not_its_layers() {
        let mut ds = vec![
            disk("/media/archive", 3300.0, 3667.0),
            disk("/media/fast", 853.0, 916.0),
            disk("/", 191.0, 215.0),
            DiskDto { kind: DiskKind::Memory, ..disk("/dev/shm", 0.0, 39.0) },
            DiskDto { kind: DiskKind::Network, ..disk("/mnt/nas", 4.0, 8.0) },
            disk("/home", 1.0, 2.0),
        ];
        // Thirty snaps and container layers, each 100% full by construction.
        ds.extend((0..30).map(|i| DiskDto {
            kind: DiskKind::Layer,
            ..disk(&format!("/snap/thing{i}"), 0.2, 0.2)
        }));
        let sys = SysDto { disks: ds, ..Default::default() };
        let drawn = |sel: &DiskSelect| -> Vec<String> {
            disk_mounts(&sys, sel).into_iter().map(|i| sys.disks[i].mount.clone()).collect()
        };

        // `all` is every real disk, largest first, capped — and `/home` is the
        // fourth, so the cap is doing something here rather than being spare.
        assert_eq!(drawn(&DiskSelect::Mode(DiskMode::All)), ["/media/archive", "/media/fast", "/"]);
        assert_eq!(drawn(&DiskSelect::Mode(DiskMode::All)).len(), DISK_GAUGE_MAX);
        // `auto` is the root filesystem, whatever its size.
        assert_eq!(drawn(&DiskSelect::Mode(DiskMode::Auto)), ["/"]);
        // A list is honoured literally and in the order given, tmpfs included,
        // and it is not capped: naming four is a request for four.
        assert_eq!(
            drawn(&DiskSelect::Named(vec![
                "/dev/shm".into(),
                "/".into(),
                "/home".into(),
                "/media/fast".into(),
            ])),
            ["/dev/shm", "/", "/home", "/media/fast"]
        );
        // A mount nothing matches is dropped rather than drawn empty.
        assert_eq!(drawn(&DiskSelect::Named(vec!["/nope".into()])), Vec::<String>::new());
        assert!(drawn(&DiskSelect::Named(vec![])).is_empty(), "an empty list draws none");
    }

    /// A mount that missed the sweep keeps its last reading, and the row says
    /// which of the two facts it is carrying.
    #[test]
    fn a_stale_mount_keeps_its_reading_without_raising_an_alarm() {
        let t = Theme::default();
        let sys = SysDto {
            disks: vec![DiskDto { stale: true, ..disk("/mnt/nas-backup", 99.0, 100.0) }],
            ..Default::default()
        };
        let (rows, b) = system_rows(&sys, 6);
        assert!(rows[4].ends_with("99/100G"), "the last reading is still drawn: {rows:?}");
        // 99% full and not red: the news is that nothing has answered for a
        // minute, not that this filesystem is about to stop the machine.
        let vx = (LEFT_W - 2) - "99/100G".chars().count() as u16;
        let fg = b.cell((vx, 4)).unwrap().fg;
        assert_ne!(fg, t.danger, "a stale reading was drawn as an alarm");
        assert_eq!(fg, t.faint, "{rows:?}");
    }

    /// A docker host is the case this exists for: the real links have to come
    /// out from behind the veths and bridges, the default route has to lead, and
    /// the rail must not grow a row per container.
    #[test]
    fn a_docker_host_draws_its_real_links_and_not_its_plumbing() {
        let mut ifs = vec![
            NetDto { default_route: false, ..net("lo", &[9e6; 8], &[9e6; 8]) },
            NetDto {
                kind: NetKind::Vpn,
                default_route: false,
                ..net("vpn-tunnel", &[3e5; 8], &[1e5; 8])
            },
            NetDto {
                kind: NetKind::Bridge,
                default_route: false,
                ..net("docker0", &[8e6; 8], &[8e6; 8])
            },
            net("enp1s0", &[1e3; 8], &[1e3; 8]),
        ];
        ifs[0].kind = NetKind::Loopback;
        // Twenty veths, as busy as the traffic they are carrying for.
        ifs.extend((0..20).map(|i| NetDto {
            kind: NetKind::Veth,
            default_route: false,
            ..net(&format!("veth{i:04x}"), &[5e6; 8], &[5e6; 8])
        }));
        let sys = SysDto { net: ifs, ..Default::default() };

        let drawn = |sel: &NetSelect| -> Vec<String> {
            net_ifaces(&sys, sel).into_iter().map(|i| sys.net[i].name.clone()).collect()
        };
        // `all` skips the double-counted kinds and leads with the default route
        // even though it is the quietest thing on the box.
        assert_eq!(drawn(&NetSelect::Mode(NetMode::All)), ["enp1s0", "vpn-tunnel"]);
        // `auto` is the old behaviour: one gauge, the default route.
        assert_eq!(drawn(&NetSelect::Mode(NetMode::Auto)), ["enp1s0"]);
        // A list is honoured literally and in the order given, bridge included.
        assert_eq!(
            drawn(&NetSelect::Named(vec!["docker0".into(), "enp1s0".into()])),
            ["docker0", "enp1s0"]
        );
        // A name nothing matches is dropped rather than drawn empty.
        assert_eq!(drawn(&NetSelect::Named(vec!["wlan9".into()])), Vec::<String>::new());
    }

    /// A link that has been silent for the whole window is not worth three rows.
    /// The default route is, busy or not — it is the way out either way.
    #[test]
    fn all_leaves_out_a_link_that_is_doing_nothing() {
        let quiet = NetDto {
            kind: NetKind::Vpn,
            default_route: false,
            ..net("tun0", &[0.0; 60], &[0.0; 60])
        };
        let route = net("enp1s0", &[0.0; 60], &[0.0; 60]);
        let sys = SysDto { net: vec![quiet.clone(), route], ..Default::default() };
        let drawn = |s: &SysDto| -> Vec<String> {
            net_ifaces(s, &NetSelect::Mode(NetMode::All))
                .into_iter()
                .map(|i| s.net[i].name.clone())
                .collect()
        };
        assert_eq!(drawn(&sys), ["enp1s0"], "an idle tunnel should not take three rows");

        // One burst anywhere in the window is enough to keep it, so a row does
        // not blink out between packets.
        let mut hist = vec![0.0; 60];
        hist[3] = 200_000.0;
        let busy = NetDto { rx_hist: hist, ..quiet.clone() };
        let sys =
            SysDto { net: vec![busy, net("enp1s0", &[0.0; 60], &[0.0; 60])], ..Default::default() };
        assert_eq!(drawn(&sys), ["enp1s0", "tun0"]);

        // Naming it explicitly still draws it: a request is not a discovery.
        let sys = SysDto { net: vec![quiet], ..Default::default() };
        assert_eq!(net_ifaces(&sys, &NetSelect::Named(vec!["tun0".into()])).len(), 1);
    }

    /// The cap is what keeps SYSTEM from eating the rail on a machine with an
    /// unusual number of real links.
    #[test]
    fn all_stops_at_the_cap_but_an_explicit_list_does_not() {
        let ifs: Vec<NetDto> = (0..6)
            .map(|i| NetDto {
                default_route: i == 0,
                ..net(&format!("eth{i}"), &[1e6; 8], &[1e6; 8])
            })
            .collect();
        let names: Vec<String> = ifs.iter().map(|n| n.name.clone()).collect();
        let sys = SysDto { net: ifs, ..Default::default() };
        assert_eq!(net_ifaces(&sys, &NetSelect::Mode(NetMode::All)).len(), NET_GAUGE_MAX);
        assert_eq!(net_ifaces(&sys, &NetSelect::Named(names)).len(), 6, "a list is a request");
    }

    /// One link is unnamed and several are named, because a name that is always
    /// there is a cell of noise on the machine that only has one interface.
    #[test]
    fn an_interface_is_named_only_when_there_is_more_than_one() {
        let one = SysDto { net: vec![net("enp1s0", &[9e6; 60], &[9e6; 60])], ..Default::default() };
        let (rows, _) = system_rows(&one, 9);
        assert!(rows[4].starts_with("NET"), "{rows:?}");
        assert!(!rows[4].contains("enp1s0"), "one link should not be named: {:?}", rows[4]);

        let two = SysDto {
            net: vec![
                net("enp1s0", &[9e6; 60], &[9e6; 60]),
                NetDto {
                    kind: NetKind::Vpn,
                    default_route: false,
                    speed_mbps: None,
                    ..net("vpn-tunnel", &[1e5; 60], &[1e5; 60])
                },
            ],
            ..Default::default()
        };
        let (rows, _) = system_rows(&two, 12);
        assert!(rows[4].contains("enp1s0"), "{:?}", rows[4]);
        assert!(rows[7].contains("vpn-tunnel"), "{:?}", rows[7]);
        // The link speed rides along when the rail has room for it.
        assert!(rows[4].contains("1G"), "the link speed is missing: {:?}", rows[4]);
    }

    /// The identity slot is the first thing to go, because the label says which
    /// gauge this is and the value is the reading — losing either would cost
    /// more than the name is worth.
    #[test]
    fn a_narrow_rail_drops_the_identity_before_the_reading() {
        let sys = SysDto {
            cpu_pct: 34.0,
            cpu_temp: Some(61.0),
            cpu_hist: vec![34.0; 60],
            cpu_model: Some("Ryzen 7 5700".into()),
            cpu_threads: Some(16),
            ..Default::default()
        };
        let wide = {
            let mut b = buf(40, 2);
            draw_system(&mut b, LRect::new(0, 0, 40, 2), &sys, &[Gauge::Cpu], &Theme::default());
            text_of(&b, 0)
        };
        assert!(wide.contains("Ryzen 7 5700 16T"), "{wide:?}");
        assert!(wide.ends_with("34% 61°"), "{wide:?}");

        let narrow = {
            let mut b = buf(14, 2);
            draw_system(&mut b, LRect::new(0, 0, 14, 2), &sys, &[Gauge::Cpu], &Theme::default());
            text_of(&b, 0)
        };
        assert!(narrow.starts_with("CPU"), "{narrow:?}");
        assert!(narrow.ends_with("34% 61°"), "the reading was cut: {narrow:?}");
        assert!(!narrow.contains("Ryzen"), "the name should have gone first: {narrow:?}");

        // The default rail is the interesting width: the model fits and the
        // thread count does not, so the count goes rather than being cut into
        // `Ryzen 7 5700 1` — which is what a live rail actually drew.
        let default_rail = {
            let mut b = buf(LEFT_W - 2, 2);
            draw_system(
                &mut b,
                LRect::new(0, 0, LEFT_W - 2, 2),
                &sys,
                &[Gauge::Cpu],
                &Theme::default(),
            );
            text_of(&b, 0)
        };
        assert_eq!(default_rail, "CPU Ryzen 7 5700   34% 61°");
    }

    /// Whole words or nothing — a truncated token reads as a fact and is not
    /// one.
    #[test]
    fn an_identity_is_elided_at_a_word_boundary() {
        assert_eq!(fit_words("Ryzen 7 5700 16T", 16), "Ryzen 7 5700 16T");
        assert_eq!(fit_words("Ryzen 7 5700 16T", 14), "Ryzen 7 5700");
        assert_eq!(fit_words("Ryzen 7 5700 16T", 12), "Ryzen 7 5700");
        assert_eq!(fit_words("Ryzen 7 5700 16T", 8), "Ryzen 7");
        // One word too long for the room leaves nothing, rather than a stump.
        assert_eq!(fit_words("Ryzen", 3), "");
        assert_eq!(fit_words("", 10), "");
    }

    /// A title too long for the fleet column scrolls, the way every rail row
    /// already does — an ellipsis there is a name you can never finish reading,
    /// and the column is narrow enough (~21 cells at 160) that most real agent
    /// titles hit it.
    ///
    /// Asserted as "the tail reaches the screen at some phase", because that is
    /// the property; the exact window at a given tick is `marquee`'s business
    /// and is covered by its own tests. Mutation-checked by putting `ellipsize`
    /// back — the tail never appears and this fails.
    #[test]
    fn a_long_fleet_title_scrolls_instead_of_ellipsizing() {
        let agents = [
            agent(1, "claude-refactoring-the-client-daemon-boundary", AgentState::Idle),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Idle),
            agent(4, "gemini", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let scene = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };

        let mut seen = String::new();
        let mut ever_wanted_anim = false;
        let mut ever_wanted_fast = false;
        for tick in 0..80 {
            let view =
                View { page: Page::Booth, focus: Focus::AllAgents, tick, ..Default::default() };
            let mut b = buf(160, 40);
            let out = draw(&mut b, 160, 40, &scene, &view, &Theme::default());
            ever_wanted_anim |= out.wants_anim;
            ever_wanted_fast |= out.wants_fast_anim;
            seen.push_str(&(0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n"));
            seen.push('\n');
        }

        assert!(seen.contains("boundary"), "the title's tail never scrolled into view");
        assert!(!seen.contains('…'), "a scrolling title should not also ellipsize:\n{seen}");
        // The clock has to be told, or the row scrolls only when something else
        // happens to repaint.
        assert!(ever_wanted_anim, "BOOTH never asked the slow clock to keep running");
        // And told *which* clock. The two are separately gated, so a title
        // scrolling at 250ms must not also drag the 120ms sprite clock along
        // behind it — every one of these agents is resting.
        assert!(!ever_wanted_fast, "a scrolling title woke the sprite clock as well");
    }

    /// The contract the loop's clocks are gated on: a frame asks for a clock
    /// when it drew something that clock is for, and asks for nothing when it
    /// did not.
    ///
    /// This is the half that matters for what an idle workbench costs. The
    /// renderer computed both flags correctly from the day they were added and
    /// the loop threw the answer away, so the client rebuilt every row, rendered
    /// every cell and scanned the whole screen for URLs four times a second to
    /// produce a diff that was empty every time. Nothing measured it because
    /// nothing asserted it.
    ///
    /// The three cases are three separate mechanisms, which is why they are
    /// worth pinning together — a still screen, a sprite (fast clock only), and
    /// the rail's own spinner (slow clock only), each of which has to be
    /// reported by a different part of the renderer.
    #[test]
    fn a_frame_asks_only_for_the_clocks_it_actually_drew_for() {
        let sys = SysDto::default();
        let theme = Theme::default();

        // Nothing moving: four resting agents with names short enough that no
        // column has to scroll one. Every tick, so a phase-dependent flag
        // cannot pass by being sampled at the right moment.
        let calm = [
            agent(1, "codex", AgentState::Idle),
            agent(2, "aider", AgentState::Idle),
            agent(3, "gemini", AgentState::Finished),
            agent(4, "amp", AgentState::Exited),
        ];
        let all = booth_fleet(&calm);
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let booth = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };
        let ws = detail(calm.to_vec(), None);
        let rail = scene(&[], Some(&ws), &sys, &[]);
        for tick in 0..40 {
            for (page, focus, scene) in
                [(Page::Booth, Focus::AllAgents, &booth), (Page::Agents, Focus::Agents, &rail)]
            {
                let view = View { page, focus, tick, fast_tick: tick, ..Default::default() };
                let mut b = buf(160, 40);
                let out = draw(&mut b, 160, 40, scene, &view, &theme);
                assert!(!out.wants_anim, "{page:?} asked the slow clock to keep running at {tick}");
                assert!(!out.wants_fast_anim, "{page:?} asked the sprite clock at {tick}");
            }
        }

        // A working agent on BOOTH is a sprite with moving hands and a title
        // that fits — the fast clock and nothing else.
        let busy = [
            agent(1, "codex", AgentState::Working),
            agent(2, "aider", AgentState::Idle),
            agent(3, "gemini", AgentState::Idle),
            agent(4, "amp", AgentState::Idle),
        ];
        let all = booth_fleet(&busy);
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let busy_booth = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };
        let view = View { page: Page::Booth, focus: Focus::AllAgents, ..Default::default() };
        let mut b = buf(160, 40);
        let out = draw(&mut b, 160, 40, &busy_booth, &view, &theme);
        assert!(out.wants_fast_anim, "a working agent's loading dots are not animating");
        assert!(!out.wants_anim, "a working sprite pinned the slow clock too");

        // The same agent on the AGENTS rail is the other way round: no sprite
        // there, but a `◐ 0s` that is a spinner over a running clock. The rail
        // used to compute that flag and drop it, which cost nothing only
        // because the loop repainted regardless.
        let ws =
            detail(vec![AgentDto { working_since_ms: Some(now_ms()), ..busy[0].clone() }], None);
        let working_rail = scene(&[], Some(&ws), &sys, &[]);
        let view = View { page: Page::Agents, focus: Focus::Agents, ..Default::default() };
        let mut b = buf(160, 40);
        let out = draw(&mut b, 160, 40, &working_rail, &view, &theme);
        assert!(out.wants_anim, "the rail's working spinner never asked for a clock");
        assert!(!out.wants_fast_anim, "the rail has no sprites and should want no sprite clock");
    }

    /// **The other rail has a marquee too, and it had no way to say so.**
    ///
    /// `draw_row` returns whether the name is scrolling and both AGENTS and
    /// PROCESSES pass it up; CHANGES threw it away, and `draw_right_rail`
    /// returned nothing to thread it through. Free while the loop repainted
    /// regardless, and a frozen client the moment the repaint was gated: the
    /// path then moved only when something unrelated redrew the screen, which
    /// on a still WORK page is the five-second heartbeat — twenty phases of
    /// `tick` at a time, so the row jumps rather than scrolls.
    ///
    /// Not an unlikely shape. The name column is `width - (2 + pin + stat + 1)`,
    /// about sixteen cells at the default rail, and a modified file two
    /// directories down is already past that.
    #[test]
    fn a_path_too_long_for_the_changes_rail_asks_the_clock_to_keep_turning() {
        let sys = SysDto::default();
        let theme = Theme::default();
        // WORK, with one resting agent and nothing else that moves, so the flag
        // has exactly one place it can have come from.
        let view = View { page: Page::Agents, ..Default::default() };
        let flag = |path: &str| {
            let c = ChangesDto {
                unstaged: vec![FileChange {
                    path: path.into(),
                    code: "M".into(),
                    added: 3,
                    deleted: 1,
                }],
                ..changes(0, 0, RepoState::Clean)
            };
            let ws = detail(vec![agent(1, "codex", AgentState::Idle)], Some(c));
            let scene = scene(&[], Some(&ws), &sys, &[]);
            let mut b = buf(160, 40);
            let out = draw(&mut b, 160, 40, &scene, &view, &theme);
            (out.wants_anim, (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n"))
        };

        let (wants, screen) = flag("crates/butai-client/src/chrome/mod.rs");
        assert!(
            !screen.contains('\u{2026}'),
            "the path ellipsized instead of scrolling:\n{screen}"
        );
        assert!(wants, "the CHANGES rail never asked the slow clock to keep running");

        // And it is the marquee asking, not the rail asking always: a path that
        // fits its column leaves the clock alone.
        let (wants, _) = flag("a.rs");
        assert!(!wants, "a path that fits woke the slow clock anyway");

        // The whole point of the flag is that the phase advances every tick,
        // which is what turns the jump back into a scroll.
        let mut seen = String::new();
        for tick in 0..80 {
            let c = ChangesDto {
                unstaged: vec![FileChange {
                    path: "crates/butai-client/src/chrome/mod.rs".into(),
                    code: "M".into(),
                    added: 3,
                    deleted: 1,
                }],
                ..changes(0, 0, RepoState::Clean)
            };
            let ws = detail(vec![agent(1, "codex", AgentState::Idle)], Some(c));
            let scene = scene(&[], Some(&ws), &sys, &[]);
            let view = View { tick, ..view.clone() };
            let mut b = buf(160, 40);
            draw(&mut b, 160, 40, &scene, &view, &theme);
            seen.push_str(&(0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n"));
        }
        assert!(seen.contains("mod.rs"), "the path's tail never scrolled into view");
    }

    /// BOOTH drops the agent's own `✳` from the name, in the fleet list and in
    /// the stage's title: the icon beside it already says what it would, and
    /// the two side by side read `▲  ✳ Wire the`.
    #[test]
    fn booth_drops_an_agents_own_star_from_its_name() {
        let sys = SysDto::default();
        let agents = [
            agent(1, "✳ Wire the export watcher up to the daemon", AgentState::Waiting),
            agent(2, "codex", AgentState::Idle),
            agent(3, "aider", AgentState::Idle),
            agent(4, "gemini", AgentState::Idle),
        ];
        let all = booth_fleet(&agents);
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let scene = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };

        // The cursor on the agent, so the stage is titled with it too.
        let rows = booth_rows(&spaces, &ms, &Folds::default(), &Arrange::default());
        let sel = rows
            .iter()
            .position(|r| matches!(r, BoothRow::Agent { sel: 0, .. }))
            .expect("the agent has a row");
        let view = View {
            page: Page::Booth,
            focus: Focus::AllAgents,
            booth_sel: sel,
            ..Default::default()
        };

        // Over enough ticks for the name to have scrolled and wrapped, the star
        // is never anywhere on screen, and the name starts where the row's
        // other names do.
        let mut moved = false;
        for tick in 0..80 {
            let view = View { tick, ..view.clone() };
            let mut b = buf(160, 40);
            draw(&mut b, 160, 40, &scene, &view, &Theme::default());
            let screen = (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
            assert!(!screen.contains('✳'), "tick {tick}:\n{screen}");
            if tick == 0 {
                // The fleet's rows only: the stage's title carries the name too.
                let col = |name: &str| {
                    screen
                        .lines()
                        .filter(|l| l.contains("├─ ") || l.contains("└─ "))
                        .find_map(|l| l.find(name).map(|i| l[..i].chars().count()))
                };
                assert_eq!(col("Wire the export"), col("codex"), "{screen}");
                assert!(screen.contains(" Wire the export"), "the stage's title:\n{screen}");
            }
            moved |= !screen.lines().any(|l| l.contains("│ ├─") && l.contains("Wire the export"));
        }
        assert!(moved, "the name never scrolled, so this proves nothing about the glyph");
    }

    /// Agents starting to wait move no row of the fleet: the list is drawn
    /// in identity order from the top of its box, whatever is waiting.
    ///
    /// Measured on the painted buffer rather than asserted about the order:
    /// anything drawn above the list that grew with what is waiting — the
    /// NEEDS YOU tray was one, until it was fixed-height — moves every row
    /// below it, and this fails.
    #[test]
    fn waiting_agents_move_no_row_of_the_fleet() {
        let sys = SysDto::default();
        let view = View { page: Page::Booth, focus: Focus::AllAgents, ..Default::default() };

        // The row the fleet list's first workspace header lands on. `caliper`
        // is unique to the fleet column, so it cannot match the compute side.
        let first_space_row = |states: [AgentState; 4]| -> (usize, String) {
            let agents = [
                agent(1, "claude", states[0]),
                agent(2, "codex", states[1]),
                agent(3, "aider", states[2]),
                agent(4, "gemini", states[3]),
            ];
            let all = booth_fleet(&agents);
            let ms = machines(&sys, &all);
            let mut b = buf(160, 40);
            let spaces = booth_spaces(&all);
            let scene = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };
            draw(&mut b, 160, 40, &scene, &view, &Theme::default());
            let rows: Vec<String> = (0..40).map(|y| text_of(&b, y)).collect();
            let y =
                rows.iter().position(|r| r.contains("caliper")).expect("caliper header on screen");
            (y, rows.join("\n"))
        };

        use AgentState::*;
        let (calm_y, calm) = first_space_row([Idle, Idle, Working, Idle]);
        assert!(!calm.contains('▲'), "{calm}");

        let (busy_y, busy) = first_space_row([Idle, Waiting, Working, Waiting]);
        assert_eq!(busy.matches('▲').count(), 2, "{busy}");
        assert_eq!(calm_y, busy_y, "the fleet list moved when agents started waiting");
    }

    /// The columns `start..end` of a painted row, as text.
    ///
    /// Not `&row[start..end]`: a span is in *cells* and a `String` indexes in
    /// bytes, and the two stopped agreeing the moment the tab bar grew a `│`.
    /// Every assertion that read a span off the bar was silently a byte slice.
    fn cells(row: &str, start: u16, end: u16) -> String {
        row.chars().skip(start as usize).take((end - start) as usize).collect()
    }

    /// Which cell `needle` starts at, counting cells rather than bytes.
    fn cell_of(row: &str, needle: &str) -> Option<usize> {
        let at = row.find(needle)?;
        Some(row[..at].chars().count())
    }

    fn ws_summary(name: &str) -> WorkspaceSummary {
        WorkspaceSummary {
            checkout: None,
            id: SessionId(1),
            name: name.into(),
            cwd: "/tmp".into(),
            agents: 0,
            waiting: 0,
            working: 0,
            finished: 0,
            questions: 0,
            exited: 0,
            unread: 0,
            processes: 0,
            changes: 0,
            conflicts: 0,
            repo_state: RepoState::Clean,
            attached_clients: 1,
            autostart: Vec::new(),
        }
    }

    /// Chrome plus the modal layer, i.e. what a caller draws when there is no
    /// pane to blit between them.
    fn draw_all(
        b: &mut Buffer,
        cols: u16,
        rows: u16,
        scene: &Scene<'_>,
        view: &View,
        theme: &Theme,
    ) -> Painted {
        let out = draw(b, cols, rows, scene, view, theme);
        draw_overlay_layer(b, cols, rows, view, theme);
        out
    }

    fn buf(cols: u16, rows: u16) -> Buffer {
        Buffer::empty(Rect::new(0, 0, cols, rows))
    }

    fn text_of(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width)
            .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()))
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    fn agent(pane: u64, title: &str, state: AgentState) -> AgentDto {
        AgentDto {
            moved_from: None,
            pane: PaneId(pane),
            title: title.into(),
            state,
            exited: None,
            question: false,
            started_ms: now_ms(),
            working_since_ms: None,
            unread: false,
            role: None,
            labels: Vec::new(),
            origin: None,
            parent: None,
            forked: false,
        }
    }

    /// An agent holding news you have not read. `code` is its exit status —
    /// `None` for a finished turn, `Some` for a corpse.
    fn unread_agent(pane: u64, title: &str, code: Option<u32>) -> AgentDto {
        let state = if code.is_some() { AgentState::Exited } else { AgentState::Finished };
        AgentDto { exited: code, unread: true, ..agent(pane, title, state) }
    }

    fn detail(agents: Vec<AgentDto>, changes: Option<ChangesDto>) -> WorkspaceDetail {
        WorkspaceDetail {
            id: SessionId(1),
            name: "proj".into(),
            cwd: "/tmp/proj".into(),
            agents,
            processes: vec![],
            changes,
            stage: None,
            autostart: Vec::new(),
        }
    }

    fn changes(ahead: usize, behind: usize, state: RepoState) -> ChangesDto {
        ChangesDto {
            branch: "main".into(),
            staged: vec![],
            unstaged: vec![FileChange {
                path: "a.rs".into(),
                code: "M".into(),
                added: 1,
                deleted: 0,
            }],
            recent_commits: vec![],
            conflicted: vec![],
            upstream: Some("origin/main".into()),
            ahead,
            behind,
            state,
            detached: false,
        }
    }

    #[test]
    fn the_stage_is_the_screen_minus_the_rails_and_borders() {
        // The one measurement that crosses the wire: the daemon sizes the pane
        // it streams to exactly this, so it has to be the box interior.
        let view = View::default();
        let r = stage_rect(120, 40, &view);
        let geom = Geom::compute(120, 40, false, view.geom, system_h_wanted(&view.gauges));
        assert_eq!(r.width, geom.stage_box.width - 2);
        assert_eq!(r.height, geom.stage_box.height - 2);
        assert_eq!(r.x, geom.stage_box.x + 1);
    }

    #[test]
    fn a_narrow_terminal_drops_the_rails_and_gives_the_stage_the_screen() {
        let r = stage_rect(60, 24, &View::default());
        assert_eq!(r.width, 58, "rails should have yielded the whole width");
    }

    #[test]
    fn agent_rows_carry_their_status_token() {
        let mut b = buf(120, 40);
        let ws = detail(
            vec![agent(1, "claude", AgentState::Waiting), agent(2, "codex", AgentState::Idle)],
            None,
        );
        draw(
            &mut b,
            120,
            40,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        let joined: String = (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("claude"), "{joined}");
        assert!(joined.contains("WAIT"), "a waiting agent should say so:\n{joined}");
        assert!(joined.contains("idle"), "{joined}");
    }

    fn child(pane: u64, title: &str, state: AgentState, parent: u64) -> AgentDto {
        AgentDto { parent: Some(PaneId(parent)), ..agent(pane, title, state) }
    }

    /// The AGENTS rail puts each helper right under the agent that started it,
    /// keeps the workspace's order among siblings, and leaves an agent whose
    /// parent has gone at the top level rather than dropping it.
    #[test]
    fn the_rail_nests_helpers_under_their_parent() {
        let agents = vec![
            agent(1, "lead", AgentState::Working),
            agent(2, "alone", AgentState::Idle),
            child(3, "tests", AgentState::Waiting, 1),
            child(4, "deep", AgentState::Idle, 3),
            child(5, "orphan", AgentState::Idle, 99),
            child(6, "docs", AgentState::Finished, 1),
        ];
        let rows = rail_agents(&agents, SessionId(1), &BTreeSet::new());
        let got: Vec<(&str, u16, usize)> =
            rows.iter().map(|r| (agents[r.idx].title.as_str(), r.depth, r.family)).collect();
        assert_eq!(
            got,
            [
                ("lead", 0, 3),
                ("tests", 1, 1),
                ("deep", 2, 0),
                ("docs", 1, 0),
                ("alone", 0, 0),
                ("orphan", 0, 0),
            ]
        );
        assert!(rows.iter().all(|r| !r.folded && r.shows == r.idx));
    }

    /// Folding hides everything under an agent and nothing else, and the folded
    /// row shows the status of the family member that most needs you: a helper
    /// waiting on a question outranks a parent that is merely working.
    #[test]
    fn a_folded_parent_hides_its_family_and_shows_its_most_urgent_member() {
        let agents = vec![
            agent(1, "lead", AgentState::Working),
            child(3, "tests", AgentState::Waiting, 1),
            child(4, "deep", AgentState::Idle, 3),
            agent(2, "alone", AgentState::Idle),
        ];
        let folds: BTreeSet<_> = [(SessionId(1), PaneId(1))].into();
        let rows = rail_agents(&agents, SessionId(1), &folds);
        let got: Vec<&str> = rows.iter().map(|r| agents[r.idx].title.as_str()).collect();
        assert_eq!(got, ["lead", "alone"]);
        assert!(rows[0].folded);
        assert_eq!(rows[0].family, 2);
        assert_eq!(agents[rows[0].shows].title, "tests", "the waiting helper speaks for the row");

        // A fold on another workspace's pane of the same number does nothing here.
        let elsewhere: BTreeSet<_> = [(SessionId(2), PaneId(1))].into();
        assert_eq!(rail_agents(&agents, SessionId(1), &elsewhere).len(), 4);

        // Nothing under it more urgent: the parent keeps its own status, and a
        // tie goes to the parent too.
        let calm =
            vec![agent(1, "lead", AgentState::Working), child(3, "t", AgentState::Working, 1)];
        let rows = rail_agents(&calm, SessionId(1), &folds);
        assert_eq!(rows[0].shows, 0);

        // A row with nothing under it cannot be folded, whatever the set says.
        let leaf: BTreeSet<_> = [(SessionId(1), PaneId(2))].into();
        assert!(rail_agents(&agents, SessionId(1), &leaf).iter().all(|r| !r.folded));
    }

    /// What the rail draws: branches in front of a helper, and `+N` with the
    /// family's most urgent status on a folded parent.
    #[test]
    fn the_rail_draws_branches_and_a_folded_count() {
        let ws = detail(
            vec![
                agent(1, "lead", AgentState::Idle),
                child(2, "tests", AgentState::Waiting, 1),
                child(3, "docs", AgentState::Idle, 1),
                agent(4, "solo", AgentState::Idle),
                child(5, "tucked", AgentState::Waiting, 4),
            ],
            None,
        );
        let mut b = buf(120, 40);
        let view = View { agent_folds: [(SessionId(1), PaneId(4))].into(), ..View::default() };
        draw(
            &mut b,
            120,
            40,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &view,
            &Theme::default(),
        );
        let screen: Vec<String> = (0..40).map(|y| text_of(&b, y)).collect();
        let row = |name: &str| {
            screen.iter().find(|l| l.contains(name)).cloned().unwrap_or_else(|| panic!("{name}"))
        };
        assert!(row("tests").contains("├ tests"), "{}", screen.join("\n"));
        assert!(row("docs").contains("└ docs"), "{}", screen.join("\n"));
        assert!(row("solo").contains("+1 solo"), "{}", screen.join("\n"));
        assert!(
            row("solo").contains("WAIT"),
            "the hidden helper is waiting:\n{}",
            screen.join("\n")
        );
        assert!(
            !screen.iter().any(|l| l.contains("tucked")),
            "folded away:\n{}",
            screen.join("\n")
        );
    }

    fn tagged(pane: u64, title: &str, state: AgentState) -> AgentDto {
        AgentDto {
            role: Some("lead".into()),
            labels: vec!["review".into(), "bug".into()],
            origin: Some("cli".into()),
            parent: None,
            ..agent(pane, title, state)
        }
    }

    fn joined(runs: &[(String, TagInk)]) -> String {
        runs.iter().map(|(t, _)| t.as_str()).collect()
    }

    /// The tags give way one step at a time as the row narrows, the person's
    /// own words last: every label, then a count of them, then the origin, then
    /// the count, then the role. Every step fits in the room it was given.
    #[test]
    fn fleet_tags_give_way_in_order() {
        let a = tagged(1, "claude", AgentState::Idle);
        for (room, want) in [
            (40, " lead  #review #bug cli"),
            (13, " lead  +2 cli"),
            (9, " lead  +2"),
            (6, " lead "),
            (5, "cli"),
            (2, ""),
        ] {
            let runs = fleet_tags(&a, room);
            assert_eq!(joined(&runs), want, "in {room} cells");
            assert!(joined(&runs).chars().count() <= room);
        }
        // An untagged chat from an older client draws nothing at all.
        assert!(fleet_tags(&agent(2, "codex", AgentState::Idle), 40).is_empty());
        // A role of your own is cut to a short chip; a built-in never is.
        let mut long = agent(3, "claude", AgentState::Idle);
        long.role = Some("release-coordinator".into());
        assert_eq!(fleet_tags(&long, 40)[0].0, " release… ");
        long.role = Some("worker".into());
        assert_eq!(fleet_tags(&long, 40)[0].0, " worker ");
        // The runs say what they are, so the row can colour them.
        let kinds: Vec<TagInk> = fleet_tags(&a, 40).into_iter().map(|(_, k)| k).collect();
        assert_eq!(kinds, [TagInk::Role, TagInk::Label, TagInk::Label, TagInk::Origin]);
    }

    /// Each role has a slot of its own, the four suggestions have fixed ones,
    /// and any other label is the same colour every time it is asked for.
    #[test]
    fn tags_take_their_colours_from_the_theme() {
        let t = Theme::default();
        let roles: Vec<Color> =
            butai_protocol::api::AGENT_ROLES.iter().map(|r| role_color(r, &t)).collect();
        assert_eq!(roles, [t.accent, t.ok, t.info, t.attention]);
        assert_eq!(label_color("blocked", &t), t.danger);
        assert_eq!(label_color("review", &t), t.info);
        assert_eq!(label_color("infra", &t), label_color("infra", &t));
        let slots = [t.accent, t.info, t.ok, t.attention];
        for l in ["infra", "perf", "docs", "x"] {
            assert!(slots.contains(&label_color(l, &t)), "#{l} left the theme");
        }
    }

    /// A context menu opens below and right of the pointer, flips to the other
    /// side of it on an axis that has no room, and never leaves the screen.
    #[test]
    fn a_context_menu_opens_beside_the_pointer() {
        let (cols, rows, w, h) = (100, 30, 20, 10);
        assert_eq!(menu_origin(cols, rows, w, h, (10, 5)), (11, 6), "below and right");
        assert_eq!(menu_origin(cols, rows, w, h, (95, 5)), (75, 6), "flipped left at the edge");
        assert_eq!(menu_origin(cols, rows, w, h, (10, 25)), (11, 15), "flipped up at the bottom");
        assert_eq!(menu_origin(cols, rows, w, h, (95, 25)), (75, 15), "both at the corner");
        // Taller than the room on either side of the pointer: against the top.
        assert_eq!(menu_origin(cols, 12, w, h, (10, 6)), (11, 0));
    }

    /// The anchored box is hit-tested where it is drawn: its first row is the
    /// line under the pointer's corner, not the centred box's. A list that is
    /// not a context menu ignores the anchor and stays centred.
    #[test]
    fn an_anchored_menu_is_clicked_where_it_is_drawn() {
        let (cols, rows) = (120, 40);
        let menu = Overlay::List(ListOverlay {
            title: "AGENT".into(),
            items: vec!["Close agent".into(), "Close others".into()],
            values: None,
            sel: 0,
            meters: None,
            kind: ListKind::Menu(MenuTarget::Tab(0)),
            anchor: None,
        });
        let centred = overlay_layout(cols, rows, &menu).rect;
        let at = menu.clone().at(10, 5);
        let rect = overlay_layout(cols, rows, &at).rect;
        assert_eq!((rect.x, rect.y), (11, 6));
        assert_ne!((rect.x, rect.y), (centred.x, centred.y));
        assert_eq!(overlay_hit(cols, rows, &at, 13, 7), Some(0));
        assert_eq!(overlay_hit(cols, rows, &at, 13, 8), Some(1));
        assert_eq!(overlay_hit(cols, rows, &at, centred.x + 3, centred.y + 1), None);

        let Overlay::List(mut space) = menu else { unreachable!() };
        space.kind = ListKind::Space;
        let space = Overlay::List(space);
        let alone = overlay_layout(cols, rows, &space).rect;
        let anchored = overlay_layout(cols, rows, &space.at(10, 5)).rect;
        assert_eq!(anchored, alone, "only a context menu follows the pointer");
    }

    /// The workspace's AGENTS rail draws a chat's tags between its name and its
    /// status, in their colours.
    #[test]
    fn the_agents_rail_shows_tags_before_the_status() {
        let mut b = buf(160, 40);
        let ws = detail(vec![tagged(1, "claude", AgentState::Waiting)], None);
        let view =
            View { geom: RailGeom { left_w: 44, ..View::default().geom }, ..View::default() };
        let theme = Theme::default();
        draw(&mut b, 160, 40, &scene(&[], Some(&ws), &SysDto::default(), &[]), &view, &theme);
        let (y, row) = (0..40)
            .map(|y| (y, text_of(&b, y)))
            .find(|(_, r)| r.contains("claude"))
            .expect("a claude row");
        let at = |s: &str| row.find(s).unwrap_or_else(|| panic!("no `{s}` in {row:?}"));
        assert!(at("claude") < at("lead") && at("lead") < at("WAIT"), "{row:?}");
        assert!(row.contains("#review #bug cli"), "{row:?}");
        let x = row[..at("lead")].chars().count() as u16;
        let cell = b.cell((x, y)).unwrap();
        assert_eq!(cell.bg, theme.accent, "the role is a chip in its colour");
        assert_eq!(cell.fg, theme.ground);
        assert!(cell.modifier.contains(Modifier::BOLD));
        assert_eq!(b.cell((x - 1, y)).unwrap().bg, theme.accent, "the chip pads its word");
        assert_ne!(b.cell((x - 2, y)).unwrap().bg, theme.accent, "the gap before it is not");
        let x = row[..at("#review")].chars().count() as u16;
        assert_eq!(b.cell((x, y)).unwrap().fg, theme.info);
    }

    /// BOOTH's fleet rows carry the tags between the name and the `↗ ✕`
    /// buttons, and never cut the name's first cells for them.
    #[test]
    fn booth_rows_show_tags_before_their_buttons() {
        let agents = [
            tagged(1, "claude", AgentState::Idle),
            tagged(2, "codex", AgentState::Waiting),
            agent(3, "aider", AgentState::Working),
            agent(4, "gemini", AgentState::Waiting),
        ];
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let view = View { page: Page::Booth, focus: Focus::AllAgents, ..Default::default() };
        let mut b = buf(160, 40);
        let spaces = booth_spaces(&all);
        let scene = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };
        draw(&mut b, 160, 40, &scene, &view, &Theme::default());
        let rows: Vec<String> = (0..40).map(|y| text_of(&b, y)).collect();
        let tree = rows
            .iter()
            .find(|r| r.contains("claude") && r.contains("↗ ✕"))
            .unwrap_or_else(|| panic!("no claude fleet row in:\n{}", rows.join("\n")));
        assert!(tree.contains("lead"), "the fleet row lost its role: {tree:?}");
        let at = |s: &str| tree.find(s).unwrap_or_else(|| panic!("no `{s}` in {tree:?}"));
        assert!(at("claude") < at("lead") && at("lead") < at("↗"), "{tree:?}");
        let codex = rows.iter().find(|r| r.contains("codex")).expect("codex in the fleet");
        assert!(codex.contains("codex "), "a name was cut for its tags: {codex:?}");
    }

    /// A computer has a colour of its own in BOOTH: on a band in the fleet, and
    /// the same ink in COMPUTE unless it is away.
    #[test]
    fn a_computer_is_named_in_its_own_colour() {
        let agents: Vec<_> = (1..=4).map(|n| agent(n, "claude", AgentState::Idle)).collect();
        let all = booth_fleet(&agents);
        let sys = SysDto::default();
        let ms = machines(&sys, &all);
        let spaces = booth_spaces(&all);
        let theme = Theme::default();
        let name = |sel: usize| {
            let view = View {
                page: Page::Booth,
                focus: Focus::AllAgents,
                booth_sel: sel,
                ..Default::default()
            };
            let mut b = buf(160, 40);
            let scene = Scene { machines: &ms, spaces: &spaces, ..scene(&[], None, &sys, &all) };
            draw(&mut b, 160, 40, &scene, &view, &theme);
            let area = booth_columns_of(160, &page_geom(160, 40, &view), &view).fleet_rows;
            let (x, _) = fleet_machine_name_span(area, 1);
            let cell = b.cell((x, area.y)).unwrap();
            (cell.symbol().to_string(), cell.fg, cell.bg)
        };
        let first = ms[0].label[..1].to_string();
        assert_eq!(name(1), (first.clone(), theme.machine, theme.machine_band));
        assert_eq!(name(0), (first, theme.machine, theme.row_bg(true)), "the cursor's ground wins");

        let compute = |live: bool| {
            let m = MachineRow { label: "gpu-box", sys: &sys, agents: 3, live };
            let view = View::default();
            let row = machine_summary(&m, false, machine_value(&m, None, &view, &theme), 0, &theme);
            let mut b = buf(34, 1);
            draw_compute_summary(&mut b, LRect::new(0, 0, 34, 1), 0, &row, &view, &theme);
            b.cell((2, 0)).unwrap().fg
        };
        assert_eq!(compute(true), theme.machine);
        assert_eq!(compute(false), theme.faint, "away still looks away");
    }

    /// An agent's own spinner is not drawn on the rail, and its name scrolls
    /// without it.
    ///
    /// Claude Code rewrites its OSC title every frame — `◐ Fix the parser`,
    /// `◑ Fix the parser` — and that title *is* the agent's name here. Fed to
    /// the marquee whole, the glyph set off across the row with the text and
    /// came round again a second later, which is what this was first reported
    /// as: a list scrolling "with the star at the beginning". Pinning it held
    /// it still; the row's status already says the same, so now it is gone.
    #[test]
    fn an_agents_own_spinner_is_not_part_of_its_name() {
        let title = "◐ Fix scrolling behaviour in agents and files";
        let ws = detail(vec![agent(1, title, AgentState::Working)], None);
        let rows = page_geom(120, 40, &View::default()).agents_rows;

        let at = |tick: u64| -> (Option<u16>, String) {
            let view = View { tick, ..View::default() };
            let mut b = buf(120, 40);
            draw(
                &mut b,
                120,
                40,
                &scene(&[], Some(&ws), &SysDto::default(), &[]),
                &view,
                &Theme::default(),
            );
            let row = text_of(&b, rows.y);
            (row.chars().position(|c| c == '◐').map(|c| c as u16), row)
        };

        let (_, first) = at(0);
        assert!(first.contains("Fix scrolling"), "the name should start at the start:\n{first}");

        // Long enough for the marquee to have left the hold and wrapped twice.
        let mut moved = false;
        for tick in 0..80 {
            let (col, row) = at(tick);
            assert_eq!(col, None, "the glyph is on the row at tick {tick}:\n{row}");
            moved |= !row.contains("Fix scrolling");
        }
        assert!(moved, "the name never scrolled, so this proves nothing about the glyph");
    }

    /// More agents than the section has rows, and the cursor still gets to all
    /// of them.
    ///
    /// The rail used to draw `agents.iter().take(height)` and stop: every agent
    /// past the fold was undrawable, and since `move_sel` walks the whole list
    /// the cursor went there anyway — off screen, with the highlight nowhere and
    /// `j` looking dead. Reported as "I can't scroll my agents", and that is
    /// exactly what it was.
    #[test]
    fn a_rail_longer_than_its_section_scrolls_to_the_cursor() {
        let agents: Vec<AgentDto> =
            (0..30).map(|i| agent(i, &format!("agent-{i:02}"), AgentState::Idle)).collect();
        let ws = detail(agents, None);
        let view = View::default();
        let rows = page_geom(120, 40, &view).agents_rows;
        assert!(
            (rows.height as usize) < 30,
            "{} rows fits all 30 agents, so this proves nothing",
            rows.height
        );

        let rail = |sel: usize| -> String {
            let view = View { agent_sel: sel, focus: Focus::Agents, ..View::default() };
            let mut b = buf(120, 40);
            draw(
                &mut b,
                120,
                40,
                &scene(&[], Some(&ws), &SysDto::default(), &[]),
                &view,
                &Theme::default(),
            );
            (0..rows.height).map(|i| text_of(&b, rows.y + i)).collect::<Vec<_>>().join("\n")
        };

        // At the top the list is unscrolled, and the last agent is over the fold.
        let top = rail(0);
        assert!(top.contains("agent-00"), "{top}");
        assert!(!top.contains("agent-29"), "the list should not fit yet:\n{top}");

        // On the last agent, it is on screen — and the first has scrolled away,
        // which is the half a `take()` could never fail.
        let bottom = rail(29);
        assert!(bottom.contains("agent-29"), "the cursor's own row is off screen:\n{bottom}");
        assert!(!bottom.contains("agent-00"), "the list did not scroll:\n{bottom}");

        // And it scrolls only far enough: the cursor is the *last* visible row,
        // not a recentred one, so the rows above it stay where the eye left them.
        let lines: Vec<&str> = bottom.lines().collect();
        assert!(lines[rows.height as usize - 1].contains("agent-29"), "{bottom}");
    }

    /// A cursor left past the end of a list that has shrunk — kill four agents
    /// and nothing walks it back — scrolls to the end of what is there rather
    /// than off the bottom of it. Without the clamp the last rows come up blank.
    #[test]
    fn a_stale_cursor_does_not_scroll_a_rail_off_its_own_end() {
        let view = View { agent_sel: 40, focus: Focus::Agents, ..View::default() };
        let rows = page_geom(120, 40, &view).agents_rows;
        let agents: Vec<AgentDto> = (0..rows.height as u64 + 3)
            .map(|i| agent(i, &format!("agent-{i:02}"), AgentState::Idle))
            .collect();
        let last = format!("agent-{:02}", agents.len() - 1);
        assert!(view.agent_sel >= agents.len(), "the cursor has to be past the end to be stale");
        let ws = detail(agents, None);
        let mut b = buf(120, 40);
        draw(
            &mut b,
            120,
            40,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &view,
            &Theme::default(),
        );
        let lines: Vec<String> = (0..rows.height).map(|i| text_of(&b, rows.y + i)).collect();
        assert!(
            lines.join("\n").contains(&last),
            "the end of the list should be shown:\n{lines:?}"
        );
        assert!(
            lines.iter().all(|l| l.contains("agent-")),
            "a clamped scroll leaves no blank rows:\n{lines:?}"
        );
    }

    /// The CHANGES rail scrolls on the same rule, and the rows it counts are the
    /// built ones — a heading is a row the cursor sits on, so a scroll measured
    /// in files alone would be short by one per section.
    #[test]
    fn the_changes_rail_scrolls_past_the_bottom_of_the_right_rail() {
        let view = View::default();
        let (list_h, _) = changes_split(&page_geom(120, 40, &view));
        let mut c = changes(0, 0, RepoState::Clean);
        // A heading plus this many files, comfortably past the rail.
        c.unstaged = (0..list_h as usize + 10)
            .map(|i| FileChange {
                path: format!("file-{i:02}.rs"),
                code: "M".into(),
                added: 1,
                deleted: 0,
            })
            .collect();
        let last = format!("file-{}.rs", c.unstaged.len() - 1);
        let rows = change_rows(&c).len();
        let ws = detail(vec![], Some(c));

        let rail = |sel: usize| -> String {
            let view = View { changes_sel: sel, focus: Focus::Changes, ..View::default() };
            let mut b = buf(120, 40);
            draw(
                &mut b,
                120,
                40,
                &scene(&[], Some(&ws), &SysDto::default(), &[]),
                &view,
                &Theme::default(),
            );
            let area = page_geom(120, 40, &view).changes_rows;
            (0..list_h).map(|i| text_of(&b, area.y + i)).collect::<Vec<_>>().join("\n")
        };

        let top = rail(0);
        assert!(top.contains("Unstaged"), "the heading is the first row:\n{top}");
        assert!(!top.contains(&last), "the list should not fit:\n{top}");

        let bottom = rail(rows - 1);
        assert!(bottom.contains(&last), "the last file is unreachable:\n{bottom}");
        assert!(!bottom.contains("Unstaged"), "the heading should have scrolled away:\n{bottom}");
    }

    #[test]
    fn the_changes_label_carries_the_branch_divergence_and_sequence_state() {
        assert_eq!(
            changes_label(&changes(2, 1, RepoState::Clean), 38),
            " CHANGES (1) · main ↑2↓1 "
        );
        // Mid-sequence the divergence is not the actionable fact.
        assert_eq!(
            changes_label(&changes(2, 1, RepoState::Rebase), 38),
            " CHANGES (1) · main · REBASING "
        );
        assert_eq!(changes_label(&changes(0, 0, RepoState::Clean), 38), " CHANGES (1) · main ");
    }

    /// The branch is the only unbounded part of the title, so it is the part
    /// that gives way — letting `draw_box` cut the label would have taken the
    /// arrows, which are the half that says whether you can push.
    #[test]
    fn a_long_branch_yields_before_the_divergence_does() {
        let long = |width| {
            let mut c = changes(2, 1, RepoState::Clean);
            c.branch = "refactor/client-daemon-boundary".into();
            changes_label(&c, width)
        };
        let label = long(38);
        assert!(label.ends_with("↑2↓1 "), "the divergence should have survived: {label}");
        assert!(label.contains("refactor/"), "as much branch as fits, not none: {label}");
        assert_eq!(label.chars().count(), 34, "wider than the box will draw: {label}");
        // Narrow enough that no useful part of the name would get through, so
        // the title says nothing about the branch rather than saying `ref…`.
        assert_eq!(long(24), " CHANGES (1) ↑2↓1 ");
    }

    #[test]
    fn the_changes_rail_lists_its_files() {
        let mut b = buf(120, 40);
        let ws = detail(vec![], Some(changes(0, 0, RepoState::Clean)));
        draw(
            &mut b,
            120,
            40,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        let joined: String = (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("Unstaged"), "{joined}");
        assert!(joined.contains("M a.rs"), "{joined}");
        assert!(joined.contains("+1 -0"), "{joined}");
    }

    /// A path too long for the rail marquees — and the status code stays where it
    /// is while it does. The code is what happened to the file, and one that
    /// slides off the left edge leaves a scrolling row that no longer says
    /// whether it is modified, added or untracked. Only the path is too long to
    /// fit, so only the path is what moves.
    #[test]
    fn a_long_path_scrolls_under_a_pinned_status_code() {
        let mut c = changes(0, 0, RepoState::Clean);
        c.unstaged[0].path = "crates/butai-client/src/chrome/an-extremely-long-name.rs".into();
        let ws = detail(vec![], Some(c));
        // Sliced to the rail's own columns: the left rail draws SYSTEM gauges on
        // these same rows, so a whole-screen row is two lists side by side.
        let rail = |b: &Buffer, y: u16, area: LRect| -> String {
            (area.x..area.x + area.width)
                .filter_map(|x| b.cell((x, y)).map(|c| c.symbol().to_string()))
                .collect::<String>()
        };
        let row_at = |tick: u64| -> String {
            let view = View { tick, ..View::default() };
            let mut b = buf(120, 40);
            draw(
                &mut b,
                120,
                40,
                &scene(&[], Some(&ws), &SysDto::default(), &[]),
                &view,
                &Theme::default(),
            );
            let area = page_geom(120, 40, &view).changes_rows;
            let heading = (0..area.height)
                .find(|i| rail(&b, area.y + i, area).contains("Unstaged"))
                .expect("no Unstaged heading");
            rail(&b, area.y + heading + 1, area)
        };
        // `marquee` holds for three ticks before it starts, so these are one
        // frame before the move and several after it.
        let held = row_at(0);
        let moved = row_at(9);
        assert_ne!(held, moved, "the path should have scrolled by now:\n{held}\n{moved}");
        for (tick, row) in [(0, &held), (9, &moved)] {
            assert!(
                row.starts_with("  M "),
                "tick {tick}: the code should still lead the row: {row:?}"
            );
            assert!(row.trim_end().ends_with("+1 -0"), "tick {tick}: lost the stat: {row:?}");
        }
    }

    /// A conflict is what is blocking you, so the rail leads with it — above
    /// the unstaged work, and never *as* unstaged work, which would offer `s`
    /// on a file that cannot be staged. The box label says what git is in the
    /// middle of, so the state is readable without opening anything.
    #[test]
    fn a_conflict_leads_the_changes_rail_and_is_not_listed_as_unstaged() {
        let mut c = changes(0, 0, RepoState::Merge);
        c.conflicted = vec![butai_protocol::api::ConflictFile {
            path: "conflict.txt".into(),
            base: true,
            ours: true,
            theirs: true,
        }];
        let ws = detail(vec![], Some(c.clone()));
        let mut b = buf(120, 40);
        draw(
            &mut b,
            120,
            40,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        let joined: String = (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        let conflicts = joined.find("Conflicts").expect("no Conflicts heading");
        let unstaged = joined.find("Unstaged").expect("no Unstaged heading");
        assert!(conflicts < unstaged, "conflicts should lead:\n{joined}");
        assert!(joined.contains("conflict.txt"), "{joined}");
        assert!(
            joined.contains("MERGING"),
            "the label should say what git is mid-way through:\n{joined}"
        );

        // And the row model agrees, which is what the verbs are chosen from.
        let rows = change_rows(&c);
        assert!(matches!(rows[0], ChangeRow::Header("Conflicts")), "{rows:?}");
        assert!(matches!(rows[1], ChangeRow::Conflicted { path } if path == "conflict.txt"));
        assert!(
            !rows.iter().any(
                |r| matches!(r, ChangeRow::File { change, .. } if change.path == "conflict.txt")
            ),
            "a conflicted file must not also be an unstaged row: {rows:?}"
        );
    }

    /// The bug the daemon's footer has today: below ~88 columns its three zones
    /// are each bounded only by the screen edge, so they overwrite each other.
    #[test]
    fn the_footer_zones_do_not_collide_at_any_width() {
        for cols in [60u16, 72, 80, 88, 96, 104, 120] {
            let mut b = buf(cols, 24);
            let ws = detail(vec![agent(1, "codex", AgentState::Waiting)], None);
            draw(
                &mut b,
                cols,
                24,
                &scene(&[], Some(&ws), &SysDto::default(), &[]),
                &View::default(),
                &Theme::default(),
            );
            let footer = text_of(&b, 23);
            assert!(footer.chars().count() <= cols as usize, "footer overran {cols}: {footer:?}");
            // Whatever fits, the workspace name must never run into the notice.
            if let Some(dot) = footer.chars().position(|c| c == '●') {
                let left: String = footer.chars().take(dot).collect();
                assert!(
                    left.trim_end().chars().count() < dot,
                    "left zone touched the notice at {cols}: {footer:?}"
                );
            }
        }
    }

    /// The footer names the branch, not only the CHANGES label.
    ///
    /// Which branch you are on is the thing to be sure of before an agent
    /// starts writing, and the rail can be scrolled, narrow, or shut — so it
    /// goes in the one row that is always there. Found missing by running the
    /// workbench: the daemon's footer had it and the port dropped it.
    /// The footer's path has to say *which machine* it is on once there is more
    /// than one, or it names a directory that exists on all of them.
    ///
    /// Read off the painted row, not built from the same pieces the drawing
    /// used, because agreeing with itself would prove nothing about what is on
    /// screen.
    #[test]
    fn the_footer_path_names_its_machine_when_there_is_more_than_one() {
        let ws = detail(vec![], Some(changes(0, 0, RepoState::Clean)));
        let summary = ws_summary("proj");

        // One machine: nothing to qualify, and the bare path stays bare. This
        // half is the regression guard — qualifying always would put a hostname
        // in front of every single-machine user's footer.
        let local = [Tab::new(&summary, None, true)];
        let mut b = buf(120, 24);
        draw(
            &mut b,
            120,
            24,
            &scene(&local, Some(&ws), &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        let footer = text_of(&b, 23);
        assert!(footer.contains(" /tmp/proj"), "{footer:?}");
        assert!(!footer.contains(":/tmp/proj"), "a lone machine needs no qualifying: {footer:?}");

        // Two machines, showing the remote one: the path says where it is, in
        // scp's spelling.
        let remote = [Tab::new(&summary, Some("gpu-box"), true)];
        let mut b = buf(120, 24);
        draw(
            &mut b,
            120,
            24,
            &scene(&remote, Some(&ws), &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        let footer = text_of(&b, 23);
        assert!(
            footer.contains("gpu-box:/tmp/proj"),
            "the footer must name the machine its path is on: {footer:?}"
        );
        assert!(footer.contains("(main)"), "and keep the branch: {footer:?}");
    }

    #[test]
    fn the_footer_says_which_branch_you_are_on() {
        let ws = detail(vec![], Some(changes(0, 0, RepoState::Clean)));
        let mut b = buf(120, 24);
        draw(
            &mut b,
            120,
            24,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        assert!(text_of(&b, 23).contains("(main)"), "{:?}", text_of(&b, 23));

        // A workspace outside a repository has no branch to name, and must not
        // grow an empty pair of brackets.
        let bare = detail(vec![], None);
        let mut b = buf(120, 24);
        draw(
            &mut b,
            120,
            24,
            &scene(&[], Some(&bare), &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        assert!(!text_of(&b, 23).contains('('), "{:?}", text_of(&b, 23));
    }

    /// A long message is cut down, not thrown away.
    ///
    /// Found live: `ssh` failing to resolve a host produces a ~150-character
    /// error, and the footer took the same branch as a phone-width screen and
    /// showed a lone `●` — which said something had happened and nothing about
    /// what. Only a genuinely tiny middle zone degrades that far now.
    #[test]
    fn a_long_notice_is_shortened_rather_than_swallowed() {
        let long = "nosuchhost.invalid: forward failed: ssh: Could not resolve \
                    hostname nosuchhost.invalid: Name or service not known";
        let view = View { flash: Some(long.to_string()), ..Default::default() };
        let mut b = buf(160, 24);
        draw(&mut b, 160, 24, &scene(&[], None, &SysDto::default(), &[]), &view, &Theme::default());
        let footer = text_of(&b, 23);
        assert!(footer.contains("Could not resolve"), "the message was swallowed: {footer:?}");
        assert!(footer.chars().count() <= 160, "footer overran: {footer:?}");

        // At every width it either says something or shows the marker, and
        // never overruns.
        for cols in [40u16, 60, 80, 100, 120, 160, 200] {
            let mut b = buf(cols, 24);
            draw(
                &mut b,
                cols,
                24,
                &scene(&[], None, &SysDto::default(), &[]),
                &view,
                &Theme::default(),
            );
            let footer = text_of(&b, 23);
            assert!(footer.chars().count() <= cols as usize, "overran at {cols}: {footer:?}");
            assert!(
                footer.contains('●') || footer.contains("nosuchhost"),
                "said nothing at {cols}: {footer:?}"
            );
        }
    }

    #[test]
    fn zen_collapses_the_rails_to_status_markers() {
        let mut b = buf(120, 24);
        let ws = detail(
            vec![agent(1, "claude", AgentState::Waiting), agent(2, "codex", AgentState::Working)],
            Some(changes(0, 0, RepoState::Clean)),
        );
        let view = View { zen: true, ..Default::default() };
        draw(
            &mut b,
            120,
            24,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &view,
            &Theme::default(),
        );
        let joined: String = (0..24).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("A!"), "a waiting agent should mark the strip:\n{joined}");
        assert!(joined.contains("A~"), "a working agent should too:\n{joined}");
        assert!(joined.contains("C1"), "the change count should survive zen:\n{joined}");
        // Zen is four columns a side, so the stage takes almost everything.
        let stage = stage_rect(120, 24, &view);
        assert_eq!(stage.width, 120 - 4 - 4 - 2);
    }

    #[test]
    fn an_overlay_covers_what_is_behind_it() {
        // A modal that lets the rails show through is unreadable over a busy
        // stage, so it must clear its own rectangle.
        let mut b = buf(100, 30);
        let ws = detail(vec![agent(1, "claude", AgentState::Idle)], None);
        let plain = View::default();
        draw_all(
            &mut b,
            100,
            30,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &plain,
            &Theme::default(),
        );
        let before: String = (0..30).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(before.contains("claude"));

        let view = View {
            overlay: Some(Overlay::List(ListOverlay {
                title: "AGENTS".into(),
                items: vec!["codex".into(), "gemini".into()],
                values: None,
                sel: 0,
                kind: ListKind::SpawnAgent,
                meters: None,
                anchor: None,
            })),
            ..Default::default()
        };
        draw_all(
            &mut b,
            100,
            30,
            &scene(&[], Some(&ws), &SysDto::default(), &[]),
            &view,
            &Theme::default(),
        );
        let after: String = (0..30).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(after.contains("AGENTS"), "{after}");
        assert!(after.contains("gemini"), "the modal should list its items:\n{after}");
    }

    fn picker(names: &[&str], meters: Option<Vec<u8>>, sel: usize) -> View {
        View {
            overlay: Some(Overlay::List(ListOverlay {
                title: "SPAWN AGENT".into(),
                items: names.iter().map(|s| s.to_string()).collect(),
                values: None,
                sel,
                kind: ListKind::SpawnAgent,
                meters,
                anchor: None,
            })),
            ..Default::default()
        }
    }

    fn screen_of(view: &View, cols: u16, rows: u16) -> String {
        let mut b = buf(cols, rows);
        draw_all(
            &mut b,
            cols,
            rows,
            &scene(&[], None, &SysDto::default(), &[]),
            view,
            &Theme::default(),
        );
        (0..rows).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n")
    }

    /// The bar is a hint, so it goes where there is no room for a hint: under
    /// 60 columns or under 16 rows the picker is the names alone, in the same
    /// order, and nothing stands in for the bar.
    #[test]
    fn the_pickers_bars_are_drawn_only_where_there_is_room() {
        let view = picker(&["claude", "codex", "aider"], Some(vec![6, 3, 0]), 0);

        let roomy = screen_of(&view, 80, 24);
        assert!(roomy.contains("claude  ██████"), "{roomy}");
        assert!(
            roomy.contains("codex   ███░░░"),
            "the bars share one column:
{roomy}"
        );
        assert!(
            roomy.contains("aider   ░░░░░░"),
            "an unused agent keeps an empty track:
{roomy}"
        );

        for (cols, rows) in [(59u16, 24u16), (80, 15), (30, 8)] {
            let small = screen_of(&view, cols, rows);
            assert!(small.contains("codex"), "{cols}x{rows}:\n{small}");
            assert!(!small.contains('█') && !small.contains('░'), "{cols}x{rows}:\n{small}");
        }
        assert!(meters_fit(60, 16) && !meters_fit(59, 16) && !meters_fit(60, 15));
    }

    #[test]
    fn a_picker_without_meters_draws_as_it_always_did() {
        let screen = screen_of(&picker(&["claude", "codex"], None, 0), 100, 30);
        assert!(!screen.contains('█') && !screen.contains('░'), "{screen}");
    }

    /// A box shorter than its list used to draw the first rows and stop, so a
    /// cursor that walked past them was on a row nobody could see. It now
    /// scrolls with the cursor, and a click lands on the row it was painted on.
    #[test]
    fn a_short_box_scrolls_to_keep_the_cursor_in_view() {
        let names: Vec<String> = (0..12).map(|i| format!("agent{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let (cols, rows) = (60u16, 12u16); // room for 8 - 2 = 6 lines

        let top = screen_of(&picker(&refs, None, 0), cols, rows);
        assert!(top.contains("agent00") && !top.contains("agent11"), "{top}");
        assert!(top.contains('▼') && !top.contains('▲'), "more below, nothing above:\n{top}");

        let end = picker(&refs, None, 11);
        let bottom = screen_of(&end, cols, rows);
        assert!(bottom.contains("agent11") && !bottom.contains("agent00"), "{bottom}");
        assert!(bottom.contains('▲') && !bottom.contains('▼'), "{bottom}");

        // The last drawn line is the cursor's, and pressing it resolves to it.
        let o = overlay_layout(cols, rows, end.overlay.as_ref().unwrap());
        let last_row = o.rect.y + o.rect.height - 2;
        assert_eq!(
            overlay_hit(cols, rows, end.overlay.as_ref().unwrap(), o.rect.x + 3, last_row),
            Some(11)
        );
        let first_row = o.rect.y + 1;
        assert_eq!(
            overlay_hit(cols, rows, end.overlay.as_ref().unwrap(), o.rect.x + 3, first_row),
            Some(6),
            "the top line of the window is row 6, not row 0"
        );
    }

    #[test]
    fn an_overlay_never_overruns_a_small_screen() {
        for (cols, rows) in [(40u16, 12u16), (60, 20), (100, 30), (200, 60)] {
            let mut b = buf(cols, rows);
            let view = View {
                overlay: Some(Overlay::Confirm(ConfirmOverlay {
                    title: "DISCARD".into(),
                    header: "M src/main.rs  +12 -3".into(),
                    yes: false,
                    kind: ConfirmKind::Discard { path: "src/main.rs".into() },
                })),
                ..Default::default()
            };
            draw_all(
                &mut b,
                cols,
                rows,
                &scene(&[], None, &SysDto::default(), &[]),
                &view,
                &Theme::default(),
            );
            for y in 0..rows {
                assert!(
                    text_of(&b, y).chars().count() <= cols as usize,
                    "overlay overran {cols}x{rows} on row {y}"
                );
            }
        }
    }

    #[test]
    fn a_list_overlay_marks_and_moves_its_cursor() {
        let mut list = ListOverlay {
            title: "SPAWN AGENT".into(),
            items: vec!["claude".into(), "codex".into(), "aider".into()],
            values: None,
            sel: 0,
            kind: ListKind::SpawnAgent,
            meters: None,
            anchor: None,
        };
        list.move_sel(-1);
        assert_eq!(list.sel, 0, "should not walk off the top");
        list.move_sel(1);
        assert_eq!(list.chosen(), Some("codex"));
        for _ in 0..10 {
            list.move_sel(1);
        }
        assert_eq!(list.chosen(), Some("aider"), "should not walk off the end");

        let mut b = buf(80, 24);
        let view = View { overlay: Some(Overlay::List(list)), ..Default::default() };
        draw_all(
            &mut b,
            80,
            24,
            &scene(&[], None, &SysDto::default(), &[]),
            &view,
            &Theme::default(),
        );
        let joined: String = (0..24).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("SPAWN AGENT"), "{joined}");
        assert!(joined.contains("claude") && joined.contains("aider"), "{joined}");
    }

    /// Wide enough for the labelled rail, given the default rails.
    const WIDE: u16 = 200;

    /// The spaces are one control on the bar, and it says which one you are on.
    ///
    /// Read off the painted buffer rather than from [`spaces_button_span`], for
    /// the same reason the chip test is: a span and a drawing that agree with
    /// each other prove nothing about where the control actually landed.
    #[test]
    fn the_tab_bar_carries_one_spaces_button_and_names_the_one_you_are_on() {
        let sys = SysDto::default();
        for page in Page::ORDER {
            let view = View { page, ..Default::default() };
            let mut b = buf(WIDE, 30);
            draw(&mut b, WIDE, 30, &scene(&[], None, &sys, &[]), &view, &Theme::default());
            let bar = text_of(&b, 0);
            let geom = Geom::compute(WIDE, 30, false, view.geom, system_h_wanted(&view.gauges));
            let (start, end) =
                spaces_button_span(&geom.tabbar, &view, 1).expect("wide enough for it");
            let drawn: String =
                bar.chars().skip(start as usize).take((end - start) as usize).collect();
            assert_eq!(drawn, spaces_label(&view), "the spaces button at {start}..{end} of: {bar}");
            assert!(drawn.contains(page.label()), "it should name `{}`: {drawn:?}", page.label());
            // The other five are *not* on the row. That is the difference
            // between this and the six buttons it replaces, and it is what the
            // 36 columns it gives back are made of.
            for other in Page::ORDER.iter().filter(|p| **p != page) {
                assert!(
                    !bar.contains(other.label()),
                    "`{}` should be in the menu, not on the bar: {bar}",
                    other.label()
                );
            }
        }
    }

    /// **The ink has no hole in it, on any page.**
    ///
    /// This is the whole point of reserving columns rather than padding the
    /// label: `[agents       v]` was a button with a five-column badge field and
    /// a padded name inside its own brackets, and it read as a rendering fault.
    /// Nothing between the brackets may be two spaces wide, on the longest space
    /// name or the shortest.
    #[test]
    fn the_spaces_button_has_no_gap_inside_its_brackets() {
        for page in Page::ORDER.iter().chain([&Page::Booth, &Page::Settings]) {
            let view = View { page: *page, ..Default::default() };
            let label = spaces_label(&view);
            assert!(!label.contains("  "), "`{}` draws a hole: {label:?}", page.label());
            assert!(label.starts_with('[') && label.ends_with(&format!(" {SPACES_MARK}]")));
        }
    }

    /// The reservation is what does not move — not the button.
    ///
    /// `docker` is six characters and `git` is three, so the ink is a different
    /// width on each. What has to stay put is where the chips stop, or the strip
    /// beside it would reflow every time you changed page.
    #[test]
    fn the_columns_held_for_the_spaces_button_do_not_move() {
        let geom = Geom::compute(WIDE, 30, false, default_geom(), 0);
        let left = tabbar_cluster(&geom.tabbar, 1).left;
        for page in Page::ORDER.iter().chain([&Page::Booth]) {
            let view = View { page: *page, ..Default::default() };
            assert_eq!(
                tabbar_cluster(&geom.tabbar, 1).left,
                left,
                "`{}` moved where the chips stop",
                page.label()
            );
            // ...and the ink stays inside the columns held for it, right-aligned
            // so its closing bracket is where every other page's is.
            let (bs, be) = spaces_button_span(&geom.tabbar, &view, 1).expect("wide enough");
            assert!(bs >= left, "`{}` overflows its reservation", page.label());
            assert_eq!(
                be,
                spaces_button_span(&geom.tabbar, &View::default(), 1).unwrap().1,
                "`{}` does not end where the others do",
                page.label()
            );
        }
        // Off a space the button says so rather than naming one.
        let booth = View { page: Page::Booth, ..Default::default() };
        assert!(spaces_label(&booth).contains("views"), "{}", spaces_label(&booth));
    }

    /// The badge is gone from the bar and kept in the menu.
    ///
    /// It used to ride the button, and before that the view rail, on the
    /// argument that a signal from a space you are not on needs somewhere that
    /// survives every page. A waiting agent already says so five other ways —
    /// its rail row, its workspace chip, the booth chip, the footer and a bell —
    /// so the bar stays quiet and the menu carries the counts.
    #[test]
    fn the_bar_carries_no_badge_and_the_menu_still_does() {
        let sys = SysDto::default();
        let ws = detail(vec![agent(1, "claude", AgentState::Waiting)], None);
        for page in [Page::Docs, Page::Docker, Page::Agents] {
            let view = View { page, ..Default::default() };
            let mut b = buf(WIDE, 30);
            draw(&mut b, WIDE, 30, &scene(&[], Some(&ws), &sys, &[]), &view, &Theme::default());
            let bar = text_of(&b, 0);
            assert!(!bar.contains('!'), "the bar should stay quiet, read: {bar}");
            // The signal is in the menu instead, on the row it belongs to.
            let rows = spaces_menu_rows(&view, Some(&ws), None);
            assert!(rows[0].contains("1!"), "AGENTS' row should carry it: {:?}", rows[0]);
        }
    }

    /// The menu lists every space with its badge, and opens on the one you are
    /// on — the rail's row order and marking, in a box.
    #[test]
    fn the_spaces_menu_lists_them_all_with_their_badges() {
        let ws = detail(vec![agent(1, "claude", AgentState::Waiting)], None);
        let view = View { page: Page::Docker, ..Default::default() };
        let rows = spaces_menu_rows(&view, Some(&ws), None);
        assert_eq!(rows.len(), Page::ORDER.len());
        for (row, p) in rows.iter().zip(Page::ORDER) {
            assert!(row.contains(p.label()), "row {row:?} should name `{}`", p.label());
            assert_eq!(
                row.starts_with('>'),
                p == Page::Docker,
                "the cursor mark belongs to the page you are on: {row:?}"
            );
        }
        assert!(rows[0].ends_with("1!"), "AGENTS should carry its badge: {:?}", rows[0]);
    }

    /// The whole point of the exercise: a page that owns the width gets the
    /// columns the rails were holding, and the pane measurement the daemon is
    /// told about follows it rather than being left behind.
    #[test]
    fn a_page_that_owns_the_width_gets_the_rails_columns_and_tells_the_daemon() {
        let work = View::default();
        let work_geom = page_geom(WIDE, 40, &work);

        for page in Page::ORDER.iter().filter(|p| p.owns_full_width()) {
            let view = View { page: *page, ..Default::default() };
            let geom = page_geom(WIDE, 40, &view);
            assert_eq!(
                (geom.stage_box.x, geom.stage_box.width),
                (0, WIDE),
                "`{}` should own the whole band, edge to edge",
                page.label()
            );
            assert!(
                geom.stage_box.width > work_geom.stage_box.width,
                "`{}` should be wider than WORK's stage, not narrower",
                page.label()
            );
            // The measurement that crosses the wire has to be inside the band it
            // was widened to, or the daemon renders frames the wrong shape.
            let pane = stage_rect(WIDE, 40, &view);
            assert!(pane.x >= geom.stage_box.x, "`{}` pane starts left of its band", page.label());
            assert!(
                pane.x + pane.width <= geom.stage_box.x + geom.stage_box.width,
                "`{}` pane runs past its band",
                page.label()
            );
        }

        // WORK and DIFF are not widened: the rails are what those pages are for.
        for page in [Page::Agents, Page::Diff] {
            let view = View { page, ..Default::default() };
            assert_eq!(
                page_geom(WIDE, 40, &view).stage_box,
                work_geom.stage_box,
                "`{}` must keep the stage between the rails",
                page.label()
            );
        }
    }

    /// BOOTH belongs to the tab bar, beside the workspaces it is a peer of —
    /// never to the spaces menu, which lists ways of looking at *one* workspace.
    #[test]
    fn booth_is_on_the_tab_bar_and_never_among_the_spaces() {
        assert!(!Page::ORDER.contains(&Page::Booth), "BOOTH is not a view of a workspace");

        let sys = SysDto::default();
        for page in [Page::Booth, Page::Agents, Page::Files] {
            let view = View { page, ..Default::default() };
            let mut b = buf(WIDE, 30);
            draw(&mut b, WIDE, 30, &scene(&[], None, &sys, &[]), &view, &Theme::default());
            let geom = page_geom(WIDE, 30, &view);

            // On the bar, at its own span, bracketed when it is the one you are on.
            let bar = text_of(&b, 0);
            let (hx, hend) = tabbar_booth_span(&geom.tabbar);
            let drawn: String = bar.chars().skip(hx as usize).take((hend - hx) as usize).collect();
            assert!(
                drawn.contains(TAB_BOOTH_LABEL),
                "the BOOTH chip should be at {hx}..{hend} of: {bar}"
            );
            assert_eq!(
                drawn.starts_with('['),
                page == Page::Booth,
                "the chip is bracketed exactly when BOOTH is showing: {drawn:?}"
            );

            // And never among the spaces — not on the button, not in the menu.
            assert!(!spaces_label(&view).contains(TAB_BOOTH_LABEL));
            for row in spaces_menu_rows(&view, None, None) {
                assert!(
                    !row.contains(TAB_BOOTH_LABEL),
                    "the menu must not carry BOOTH, read {row:?}"
                );
            }
        }
    }

    /// The control is the same at every width the bar can carry it at, and on a
    /// bar too narrow it is dropped rather than shrunk.
    ///
    /// There is no second layout any more: the rail-versus-buttons switch used
    /// to rearrange the whole screen as the terminal crossed 154 columns, and
    /// the button either fits or it does not.
    #[test]
    fn the_spaces_button_is_dropped_whole_on_a_bar_that_cannot_hold_it() {
        let view = View::default();
        let mut narrowest = None;
        for cols in 40u16..=WIDE {
            let geom = Geom::compute(cols, 30, false, view.geom, system_h_wanted(&view.gauges));
            match spaces_button_span(&geom.tabbar, &view, 1) {
                Some((s, e)) => {
                    assert_eq!(
                        e - s,
                        spaces_label(&view).chars().count() as u16,
                        "at {cols} cols the button was resized rather than kept or dropped"
                    );
                    narrowest.get_or_insert(cols);
                }
                // Once dropped it must stay dropped as the terminal narrows —
                // no width where it flickers back.
                None => assert!(
                    narrowest.is_none_or(|n| cols < n),
                    "the button came back at {cols} cols after being dropped"
                ),
            }
        }
        assert!(narrowest.is_some(), "it should fit somewhere in 40..={WIDE}");
    }

    /// The `[x]` on the active chip is painted at the columns the hit test
    /// reports, which is the whole point of the two coming from one place.
    #[test]
    fn the_active_chip_carries_a_close_button_where_it_is_hit() {
        let sys = SysDto::default();
        let (a, b_) = (ws_summary("alpha"), ws_summary("beta"));
        let tabs = [Tab::new(&a, None, true), Tab::new(&b_, None, true)];
        for active in 0..2usize {
            let view = View { tab: active, ..Default::default() };
            let mut b = buf(120, 30);
            draw(&mut b, 120, 30, &scene(&tabs, None, &sys, &[]), &view, &Theme::default());
            let bar = text_of(&b, 0);
            let geom = Geom::compute(120, 30, false, view.geom, system_h_wanted(&view.gauges));
            let (start, end) = tab_close_span(&geom.tabbar, &tabs, &view, 1).unwrap();
            let drawn: String =
                bar.chars().skip(start as usize).take((end - start) as usize).collect();
            assert_eq!(drawn, TAB_CLOSE_MARK, "tab {active}'s close button in: {bar}");
            // Exactly one on the bar, so the mark cannot be read as belonging
            // to the chip beside it.
            assert_eq!(bar.matches(TAB_CLOSE_MARK).count(), 1, "{bar}");
        }
    }

    /// The Docs page is the Files page over a different listing: the same tree
    /// column and the same reader, saying which of the two it is.
    #[test]
    fn the_docs_page_is_the_files_widget_over_markdown() {
        let sys = SysDto::default();
        let docs = Files {
            cols: vec![Column {
                dir: String::new(),
                entries: vec![
                    FileEntry {
                        name: "README.md".into(),
                        path: "README.md".into(),
                        is_dir: false,
                        changed: false,
                    },
                    FileEntry {
                        name: "docs".into(),
                        path: "docs".into(),
                        is_dir: true,
                        changed: false,
                    },
                ],
                sel: 0,
            }],
            col: 0,
            open: None,
        };
        let view = View { page: Page::Docs, ..Default::default() };
        let mut b = buf(120, 30);
        let sc = Scene { docs: Some(&docs), ..scene(&[], None, &sys, &[]) };
        draw(&mut b, 120, 30, &sc, &view, &Theme::default());
        let screen: String = (0..30).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(
            screen.contains(" docs "),
            "the browser's root column should name the space: {screen}"
        );
        assert!(screen.contains("README.md"), "{screen}");
        assert!(screen.contains(FILES_FIND_LABEL), "the [find] button is missing: {screen}");
    }

    /// The markdown filter is the Docs page's whole difference from Files.
    #[test]
    fn the_docs_filter_keeps_writing_and_drops_code() {
        for (name, dir) in [("README", false), ("notes.md", false), ("A.MARKDOWN", false)] {
            assert!(is_doc(name, dir), "{name} should be a doc");
        }
        for (name, dir) in [("main.rs", false), ("Cargo.toml", false)] {
            assert!(!is_doc(name, dir), "{name} should not be a doc");
        }
        // Directories stay, because the markdown is inside them — except the
        // two that are only ever build output.
        assert!(is_doc("src", true));
        assert!(!is_doc("target", true));
        assert!(!is_doc("node_modules", true));
    }

    #[test]
    fn the_tab_bar_offers_a_machine_as_well_as_a_project() {
        let sys = SysDto::default();
        let mut b = buf(120, 30);
        draw(&mut b, 120, 30, &scene(&[], None, &sys, &[]), &View::default(), &Theme::default());
        let bar = text_of(&b, 0);
        let host = bar.find(TAB_HOST_LABEL).expect("the machines button is missing");
        let new = bar.find(TAB_NEW_LABEL).expect("the [+ new] button is missing");
        // Left of `[+ new]`, and clear of it: the two must not overlap or share
        // a column, or one is unclickable.
        assert!(host + TAB_HOST_LABEL.len() < new, "{bar}");
    }

    /// One machines control, whatever the count, painted where it is hit.
    ///
    /// There were two: `[+ host]` and an `N hosts` count beside it, both opening
    /// the same picker. The count was painted last and had to be positioned
    /// against whichever furniture happened to be on the right, which is how it
    /// once landed straight through `docs`.
    #[test]
    fn the_machines_button_counts_and_lands_on_nothing_else() {
        let sys = SysDto::default();
        let view = View::default();
        for daemons in [1usize, 2, 3, 12] {
            let mut b = buf(120, 30);
            let sc = Scene { daemons, ..scene(&[], None, &sys, &[]) };
            draw(&mut b, 120, 30, &sc, &view, &Theme::default());
            let bar = text_of(&b, 0);
            let label = machines_label(daemons);
            // One machine is an offer; past one it is the roll call and says how
            // many.
            assert_eq!(
                label.contains(&daemons.to_string()),
                daemons > 1,
                "the label should count only past one machine: {label:?}"
            );
            let geom = Chrome::compute(120, 30, false, view.geom, system_h_wanted(&view.gauges));
            let (bx, bend) = machines_span(&geom.tabbar, daemons);
            assert_eq!(cells(&bar, bx, bend), label, "the span is off the button: {bar}");
            // Exactly one of it on the row, and clear of everything else.
            assert_eq!(bar.matches(&label).count(), 1, "{bar}");
            let mut controls: Vec<(u16, u16)> =
                spaces_button_span(&geom.tabbar, &view, daemons).into_iter().collect();
            controls.push(tabbar_new_span(&geom.tabbar));
            controls.push(tabbar_booth_span(&geom.tabbar));
            for (s, e) in controls {
                assert!(bend <= s || bx >= e, "the machines button overlaps ({s}, {e}): {bar}");
            }
        }
    }

    /// The rule between BOOTH and the chips is drawn, and no chip is under it.
    #[test]
    fn a_rule_separates_booth_from_the_workspace_chips() {
        let sys = SysDto::default();
        let (a, b_) = (ws_summary("alpha"), ws_summary("beta"));
        let tabs = [Tab::new(&a, None, true), Tab::new(&b_, None, true)];
        let view = View::default();
        let mut b = buf(120, 30);
        draw(&mut b, 120, 30, &scene(&tabs, None, &sys, &[]), &view, &Theme::default());
        let bar = text_of(&b, 0);
        let geom = Chrome::compute(120, 30, false, view.geom, system_h_wanted(&view.gauges));
        let sep = tabbar_sep_x(&geom.tabbar).expect("120 columns can afford a rule");
        assert_eq!(
            cells(&bar, sep, sep + 1),
            TAB_SEP,
            "the rule should be at column {sep} of: {bar}"
        );
        // Clear of the BOOTH chip on one side and the first chip on the other.
        assert!(sep >= tabbar_booth_span(&geom.tabbar).1, "{bar}");
        let strip = tab_strip(&geom.tabbar, &tabs, &view, 1);
        for span in strip.spans.iter().flatten() {
            assert!(span.0 > sep, "a chip at {span:?} runs under the rule: {bar}");
        }

        // And on a bar too narrow to spend the columns, there is no rule and the
        // chips take them back.
        let narrow = Chrome::compute(40, 30, false, view.geom, system_h_wanted(&view.gauges));
        assert!(tabbar_sep_x(&narrow.tabbar).is_none(), "40 columns should go unruled");
        assert_eq!(tabbar_chips_x0(&narrow.tabbar), tabbar_booth_span(&narrow.tabbar).1 + 1);
    }

    /// A diff is what is on the stage, not a place you go — so it has no row
    /// and the cycle never lands on it.
    #[test]
    fn the_spaces_menu_does_not_offer_diff() {
        assert!(
            !Page::ORDER.contains(&Page::Diff),
            "diff is stage content; a row makes it look like a seventh space"
        );
        for label in Page::ORDER.iter().map(|p| p.label()) {
            assert_ne!(label, "diff");
        }
        // Cycling from a diff leaves it for a real space rather than sitting on
        // it: `Diff` is not in the order, so `next`/`prev` resolve from the
        // start of the list instead of from a position it does not have.
        assert!(Page::ORDER.contains(&Page::Diff.next()), "alt-. off a diff must reach a space");
        assert!(Page::ORDER.contains(&Page::Diff.prev()), "alt-, off a diff must reach a space");
        // And the spaces that remain still cycle through each other exactly.
        // Walked from the order's own head rather than from a page named here,
        // so adding one to the front stays a one-line change to `ORDER`.
        let head = Page::ORDER[0];
        let mut seen = vec![head];
        let mut p = head;
        for _ in 1..Page::ORDER.len() {
            p = p.next();
            seen.push(p);
        }
        assert_eq!(seen, Page::ORDER.to_vec(), "the cycle must visit every space once");
        assert_eq!(p.next(), head, "and wrap");
    }

    /// The `..` row is built from `parent_of` and `Backspace` from
    /// `Files::parent`, so they must give the same answer for every directory.
    /// They do because one calls the other — this fails if someone re-inlines it.
    #[test]
    fn the_dotdot_row_and_backspace_agree_about_up() {
        for dir in ["", "src", "src/pane", "a/b/c"] {
            let files = Files {
                cols: vec![Column { dir: dir.to_string(), ..Default::default() }],
                ..Default::default()
            };
            assert_eq!(files.parent(), parent_of(dir), "disagreed about up from {dir:?}");
        }
        assert_eq!(parent_of(""), None, "the root must not escape the workspace");
        assert_eq!(parent_of("src"), Some(String::new()), "one level up is the root");
    }

    #[test]
    fn a_narrow_tab_bar_drops_the_buttons_rather_than_the_tabs() {
        // The buttons are convenience; the tabs are what tells you where you
        // are. Where the two want the same columns the tab keeps them, so a
        // button that would land on one is not drawn at all.
        let sys = SysDto::default();
        let summary = WorkspaceSummary {
            checkout: None,
            id: SessionId(1),
            name: "a-project-with-a-long-name".into(),
            cwd: "/tmp".into(),
            agents: 0,
            waiting: 0,
            working: 0,
            finished: 0,
            questions: 0,
            exited: 0,
            unread: 0,
            processes: 0,
            changes: 0,
            conflicts: 0,
            repo_state: RepoState::Clean,
            attached_clients: 1,
            autostart: Vec::new(),
        };
        let tabs = [Tab::new(&summary, None, true)];
        // Where the chip ends: one column of margin, then the label the bar
        // actually draws for the tab you are on — bracketed, with its `[x]`.
        let chip_end = 1 + tab_label(0, &Tab::new(&summary, None, true), true).chars().count();
        for cols in [24u16, 30, 40, 60, 120] {
            let mut b = buf(cols, 20);
            draw(
                &mut b,
                cols,
                20,
                &scene(&tabs, None, &sys, &[]),
                &View::default(),
                &Theme::default(),
            );
            let bar = text_of(&b, 0);
            assert!(bar.chars().count() <= cols as usize, "the bar overran {cols} cols: {bar}");
            for label in [TAB_HOST_LABEL, TAB_NEW_LABEL] {
                if let Some(at) = cell_of(&bar, label) {
                    assert!(
                        at >= chip_end,
                        "{label} landed on the tab at {cols} cols (col {at}, chip ends {chip_end}): {bar}"
                    );
                }
            }
            // And the chip is intact as far as the screen goes.
            let visible = chip_end.min(cols as usize) as u16;
            assert!(cells(&bar, 0, visible).contains("1:a-project"), "{bar}");
        }
    }

    /// A dozen workspaces on one client: the bar keeps every fixed control and
    /// scrolls the chips under them, instead of letting the chips push them off.
    ///
    /// This is the bug the strip exists for. The rule ran the other way — the
    /// chips took the columns they wanted and `[+ new]`, `[+ host]` and the
    /// machine count were dropped one at a time as they grew — so the client
    /// with the most projects was the one with no button to open another, and
    /// the chips it spent them on ran off the right edge, where no pointer can
    /// reach them.
    #[test]
    fn a_bar_full_of_workspaces_keeps_its_controls_and_scrolls_the_chips() {
        let sys = SysDto::default();
        let names: Vec<WorkspaceSummary> =
            (0..12).map(|i| ws_summary(&format!("project-{i}"))).collect();
        let tabs: Vec<Tab<'_>> = names.iter().map(|s| Tab::new(s, None, true)).collect();
        for cols in [80u16, 120, 200] {
            for daemons in [1usize, 3] {
                let view = View::default();
                let mut b = buf(cols, 30);
                let sc = Scene { daemons, ..scene(&tabs, None, &sys, &[]) };
                draw(&mut b, cols, 30, &sc, &view, &Theme::default());
                let bar = text_of(&b, 0);
                let at = format!("{cols} cols, {daemons} machines: {bar}");

                // BOOTH and both buttons are still there.
                assert!(bar.contains(TAB_BOOTH_LABEL), "BOOTH went under the chips — {at}");
                for label in [TAB_NEW_LABEL.to_string(), machines_label(daemons)] {
                    assert!(bar.contains(&label), "`{label}` went under the chips — {at}");
                }
                let geom = page_geom(cols, 30, &view);
                let c = tabbar_cluster(&geom.tabbar, daemons);

                // Not merely on screen: no chip shares a column with any of them.
                let strip = tab_strip(&geom.tabbar, &tabs, &view, daemons);
                for (i, (s, e)) in
                    strip.spans.iter().enumerate().filter_map(|(i, s)| Some((i, (*s)?)))
                {
                    assert!(e <= c.left, "chip {i} at {s}..{e} crosses {} — {at}", c.left);
                }

                // What does not fit is reachable rather than gone: the arrow
                // names a workspace, and that workspace has no chip to click.
                //
                // Except at 80 columns, where the fixed furniture leaves the
                // strip a handful of columns — too few to spend on arrows. That
                // width is the reservation's problem, not the strip's, and it
                // reads the same as it always did.
                match strip.next {
                    Some((_, next)) => {
                        assert!(
                            strip.spans[next].is_none(),
                            "`{TAB_NEXT_LABEL}` points at a chip already on screen — {at}"
                        );
                        assert!(bar.contains(TAB_NEXT_LABEL), "the arrow is not painted — {at}");
                    }
                    None => assert!(
                        c.left - (tabbar_booth_span(&geom.tabbar).1 + 1) < MIN_STRIP,
                        "a strip with room for the arrows went without them — {at}"
                    ),
                }
                // Nothing on the row ran past the terminal.
                assert!(bar.chars().count() <= cols as usize, "the bar overran — {at}");
            }
        }
    }

    /// The strip scrolls to keep the chip you are on whole, and only that far.
    ///
    /// Derived from the active tab rather than kept as its own offset, so the
    /// drawing and the hit test cannot disagree about where a chip is. The two
    /// halves of that are asserted here: every active chip is on screen and
    /// unclipped, and walking the bar never scrolls it backwards.
    #[test]
    fn the_strip_scrolls_only_far_enough_to_keep_the_active_chip_whole() {
        let names: Vec<WorkspaceSummary> =
            (0..14).map(|i| ws_summary(&format!("project-{i}"))).collect();
        let tabs: Vec<Tab<'_>> = names.iter().map(|s| Tab::new(s, None, true)).collect();
        for cols in [80u16, 120, 200] {
            let mut walked = Vec::new();
            for tab in 0..tabs.len() {
                let view = View { tab, ..Default::default() };
                let geom = page_geom(cols, 30, &view);
                let strip = tab_strip(&geom.tabbar, &tabs, &view, 1);
                let (s, e) = strip.spans[tab].expect("the chip you are on must be on the strip");
                let want = tab_label(tab, &tabs[tab], true).chars().count() as u16;
                let alone = strip.spans.iter().flatten().count() == 1;
                assert!(
                    e - s == want || alone,
                    "the active chip is clipped at {cols} cols, tab {tab}, beside {} others",
                    strip.spans.iter().flatten().count() - 1
                );
                walked.push(strip.spans.iter().position(|s| s.is_some()).unwrap());
            }
            assert!(
                walked.windows(2).all(|w| w[0] <= w[1]),
                "walking right scrolled the strip back at {cols} cols: {walked:?}"
            );
            assert_eq!(walked[0], 0, "the strip starts scrolled at {cols} cols");
            assert!(walked.last() > Some(&0), "the strip never scrolled at {cols} cols");
        }
    }

    /// While BOOTH has the screen no chip is bracketed, so none of them may be
    /// *sized* as though it were: the bar would then paint every chip right of
    /// the active one four columns left of the span the pointer is tested
    /// against, and clicking a workspace would open its neighbour.
    #[test]
    fn no_chip_is_sized_as_the_active_one_while_booth_has_the_screen() {
        let sys = SysDto::default();
        let names: Vec<WorkspaceSummary> =
            ["alpha", "beta", "gamma"].iter().map(|n| ws_summary(n)).collect();
        let tabs: Vec<Tab<'_>> = names.iter().map(|s| Tab::new(s, None, true)).collect();
        for page in [Page::Agents, Page::Booth] {
            let view = View { page, tab: 0, ..Default::default() };
            let mut b = buf(120, 30);
            draw(&mut b, 120, 30, &scene(&tabs, None, &sys, &[]), &view, &Theme::default());
            let bar = text_of(&b, 0);
            let geom = page_geom(120, 30, &view);
            let strip = tab_strip(&geom.tabbar, &tabs, &view, 1);
            for (i, span) in strip.spans.iter().enumerate() {
                let (s, e) = span.expect("three chips fit at 120 columns");
                let drawn: String = bar.chars().skip(s as usize).take((e - s) as usize).collect();
                assert_eq!(
                    drawn,
                    tab_label(i, &tabs[i], active_chip(&view) == Some(i)),
                    "chip {i} is painted somewhere other than its span on `{}`: {bar}",
                    page.label()
                );
            }
        }
    }

    /// A pin turns the AGENTS `+` into a one-click spawn, so the label is the
    /// only place the user can see what that click is about to do. It has to
    /// name the agent, and the span the click is tested against has to follow
    /// the label it drew — a button hit in one place and painted in another is
    /// the defect this guards.
    #[test]
    fn the_agents_button_names_the_pin_it_will_spawn() {
        let ws = detail(vec![], None);
        let sys = SysDto::default();
        let view = View { pinned_agent: Some("beta".into()), ..View::default() };
        let mut b = buf(120, 40);
        draw(&mut b, 120, 40, &scene(&[], Some(&ws), &sys, &[]), &view, &Theme::default());
        let joined: String = (0..40).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("[+ beta]"), "the button should name the pin:\n{joined}");
        assert!(
            !joined.contains(AGENTS_ADD_LABEL),
            "and not the generic word beside it:\n{joined}"
        );

        let geom = Geom::compute(120, 40, false, view.geom, system_h_wanted(&view.gauges));
        let label = agents_add_label(view.pinned_agent.as_deref(), geom.left_box);
        let (start, end) = agents_add_span_for(&geom, &label);
        let row = text_of(&b, geom.left_box.y);
        let painted: String = row.chars().skip(start as usize).take(label.width()).collect();
        assert_eq!(painted, label, "row {row:?} does not carry {label:?} at {start}..{end}");

        // Too narrow to spell it and the generic word comes back, rather than a
        // name clipped into something that names a different agent.
        let narrow = Geom::compute(64, 40, false, view.geom, system_h_wanted(&view.gauges));
        assert_eq!(agents_add_label(Some("a-long-agent-name"), narrow.left_box), AGENTS_ADD_LABEL);
    }

    #[test]
    fn an_empty_list_overlay_does_not_panic() {
        let list = ListOverlay {
            title: "NOTHING".into(),
            items: vec![],
            values: None,
            sel: 0,
            kind: ListKind::SpawnAgent,
            meters: None,
            anchor: None,
        };
        assert_eq!(list.chosen(), None);
        let mut b = buf(80, 24);
        let view = View { overlay: Some(Overlay::List(list)), ..Default::default() };
        draw_all(
            &mut b,
            80,
            24,
            &scene(&[], None, &SysDto::default(), &[]),
            &view,
            &Theme::default(),
        );
    }

    /// A trail two columns deep — the root, then `src` — with a file open.
    ///
    /// Two rather than one because the trail is the thing under test: a fixture
    /// with a single column would pass every assertion the old single listing
    /// passed and none of the ones that are new.
    fn files_fixture() -> Files {
        Files {
            cols: vec![
                Column {
                    dir: String::new(),
                    entries: vec![FileEntry {
                        name: "src".into(),
                        path: "src".into(),
                        is_dir: true,
                        changed: false,
                    }],
                    sel: 0,
                },
                Column {
                    dir: "src".into(),
                    entries: vec![
                        FileEntry {
                            name: "core".into(),
                            path: "src/core".into(),
                            is_dir: true,
                            changed: false,
                        },
                        FileEntry {
                            name: "main.rs".into(),
                            path: "src/main.rs".into(),
                            is_dir: false,
                            changed: true,
                        },
                    ],
                    sel: 1,
                },
            ],
            col: 1,
            open: Some(Editor::new(
                "src/main.rs".into(),
                "fn main() {\n    println!(\"hi\");\n}\n",
                false,
            )),
        }
    }

    #[test]
    fn the_files_page_lists_a_directory_beside_the_open_file() {
        let mut b = buf(120, 30);
        let view = View { page: Page::Files, ..Default::default() };
        let sys = SysDto::default();
        let files = files_fixture();
        let scene = Scene { files: Some(&files), diff: None, ..Scene::new(&[], &sys) };
        draw(&mut b, 120, 30, &scene, &view, &Theme::default());
        let joined: String = (0..30).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        // A folder wears the `▸` the next column opens from, where the single
        // listing wrote a trailing `/`.
        assert!(joined.contains("core"), "the directory should be listed:\n{joined}");
        assert!(joined.contains("▸"), "a directory should be marked as one:\n{joined}");
        // The trail is on screen, not just the directory the cursor is in.
        assert!(joined.contains(" src "), "the trail should name its columns:\n{joined}");
        assert!(joined.contains("main.rs"), "{joined}");
        assert!(joined.contains("fn main()"), "the open file should show:\n{joined}");
        assert!(joined.contains("src/main.rs"), "the viewer should be titled:\n{joined}");
        // FILES owns the whole band, so the workspace rails are *not* here:
        // a file is not about this workspace's agents or its diff, and the
        // body they crowded got less width than the two of them together.
        // What does not move is the chrome that tells you where you are and
        // how to leave — the tab bar, and the spaces button on it.
        assert!(!joined.contains("AGENTS"), "the agents rail should be gone:\n{joined}");
        assert!(!joined.contains("CHANGES"), "the changes rail should be gone:\n{joined}");
        assert!(joined.contains("[+ new]"), "the tab bar must not move:\n{joined}");
    }

    /// The minimap is drawn beside the file, and it marks where you are.
    ///
    /// Three things at once, because each of them alone passes while the widget
    /// is useless: that it is *there*, that its texture is the file rather than
    /// a blank column, and that the rows on screen are marked on it. The last
    /// one is the whole point — a picture of the file with no "you are here" is
    /// a picture.
    #[test]
    fn the_minimap_draws_the_file_and_marks_the_window() {
        const COLS: u16 = 160;
        const ROWS: u16 = 30;
        let text: String = (0..400)
            .map(|i| if i % 5 == 0 { String::new() } else { format!("    let x{i} = {i};") })
            .collect::<Vec<_>>()
            .join("\n");
        let mut files = files_fixture();
        let mut open = Editor::new("src/main.rs".into(), &text, false);
        open.scroll = 200;
        files.open = Some(open);

        let mut b = buf(COLS, ROWS);
        let view = View { page: Page::Files, ..Default::default() };
        let sys = SysDto::default();
        let scene = Scene { files: Some(&files), diff: None, ..Scene::new(&[], &sys) };
        draw(&mut b, COLS, ROWS, &scene, &view, &Theme::default());

        let geom = page_geom(COLS, ROWS, &view);
        let inner = files_body_inner(&geom, files.depth());
        let w = minimap::width(inner.width);
        assert_eq!(w, minimap::MINIMAP_W, "the file column is wide enough for a minimap");

        let strip = |y: u16| -> String {
            (inner.right() - w..inner.right())
                .filter_map(|x| b.cell((x, y)).map(|c| c.symbol().to_string()))
                .collect()
        };
        let body_h = inner.height - 1;
        let rows: Vec<String> = (inner.y..inner.y + body_h).map(strip).collect();
        assert!(
            rows.iter().any(|r| r.contains('█') || r.contains('▓') || r.contains('▒')),
            "the minimap drew no texture at all: {rows:#?}"
        );

        // The window is marked with a background, so it is read off the cells'
        // colour rather than their glyphs.
        let lit: Vec<u16> = (inner.y..inner.y + body_h)
            .filter(|&y| {
                b.cell((inner.right() - w, y)).map(|c| c.bg) == Some(Theme::default().selection)
            })
            .collect();
        assert!(!lit.is_empty(), "the window was not marked on the minimap");
        // …and it is where the scroll actually is: two hundred lines into four
        // hundred is the middle of the strip, not the top of it.
        let want = minimap::row_of(200, body_h, 400);
        assert_eq!(lit[0], inner.y + want, "the marker is not over the rows on screen");
        assert!(
            lit.iter().max().copied() < Some(inner.y + body_h),
            "the marker ran off the bottom of the strip"
        );
    }

    /// Below the floor the file keeps its width and the minimap is dropped —
    /// never squeezed, because a scale you cannot read is cells of code spent
    /// on nothing.
    #[test]
    fn a_narrow_file_column_keeps_the_file_and_drops_the_minimap() {
        let mut files = files_fixture();
        // Two more columns of trail on an 80-cell stage leaves the file too
        // little for both.
        for dir in ["src/a", "src/a/b"] {
            files.land(
                dir.into(),
                vec![FileEntry {
                    name: "x.rs".into(),
                    path: format!("{dir}/x.rs"),
                    is_dir: false,
                    changed: false,
                }],
            );
        }
        let view = View { page: Page::Files, ..Default::default() };
        let geom = page_geom(80, 24, &view);
        let inner = files_body_inner(&geom, files.depth());
        assert_eq!(minimap::width(inner.width), 0, "a narrow column still drew a minimap");
    }

    #[test]
    fn the_files_page_never_overruns_its_column() {
        for cols in [60u16, 80, 120, 200] {
            let mut b = buf(cols, 24);
            let view = View { page: Page::Files, ..Default::default() };
            let sys = SysDto::default();
            let files = files_fixture();
            let scene = Scene { files: Some(&files), diff: None, ..Scene::new(&[], &sys) };
            draw(&mut b, cols, 24, &scene, &view, &Theme::default());
            for y in 0..24 {
                assert!(text_of(&b, y).chars().count() <= cols as usize, "overran at {cols}");
            }
        }
    }

    #[test]
    fn the_tree_cursor_stops_at_both_ends() {
        let mut files = files_fixture();
        files.move_sel(-5);
        assert_eq!(files.sel(), 0);
        for _ in 0..5 {
            files.move_sel(1);
        }
        assert_eq!(files.sel(), 1, "two entries, so the last index is 1");
    }

    #[test]
    fn walking_up_stops_at_the_workspace_root() {
        let up = |dir: &str| {
            Files {
                cols: vec![Column { dir: dir.to_string(), ..Default::default() }],
                ..Default::default()
            }
            .parent()
        };
        assert_eq!(up("src/core/deep").as_deref(), Some("src/core"));
        // One level above `src` is the root, spelled as the empty path.
        assert_eq!(up("src").as_deref(), Some(""));
        assert_eq!(up(""), None, "the root must not escape the workspace");
    }

    /// The buffer is client-side now, so the guarantee that replaced
    /// "server-side buffers survive detach" has to actually hold: the first
    /// close refuses, and only the second discards.
    #[test]
    fn a_changed_buffer_will_not_close_on_the_first_try() {
        let mut e = Editor::new("a.rs".into(), "fn main() {}\n", false);
        assert!(e.may_close(), "an unchanged buffer closes without asking");

        e.touch();
        assert!(e.dirty);
        assert!(!e.may_close(), "a changed buffer must refuse once");
        assert!(e.notice.is_some(), "and say why");
        assert!(e.may_close(), "the second press discards");
    }

    /// Saving disarms the refusal — otherwise the very next close would be
    /// treated as the confirming press and skip the warning on later edits.
    #[test]
    fn saving_clears_the_armed_discard() {
        let mut e = Editor::new("a.rs".into(), "x\n", false);
        e.touch();
        assert!(!e.may_close());
        e.saved();
        assert!(!e.dirty);
        assert!(!e.discard_armed, "a saved buffer is not armed to discard");
        e.touch();
        assert!(!e.may_close(), "the next edit warns again");
    }

    /// A truncated read is a prefix of the file. Saving it would drop
    /// everything past the daemon's cap.
    #[test]
    fn a_truncated_file_is_read_only() {
        let mut e = Editor::new("big.log".into(), "first line\n", true);
        assert!(!e.editable());
        e.edit();
        assert_eq!(e.mode, EditMode::View, "editing a partial read must be refused");
        assert!(e.notice.as_deref().is_some_and(|n| n.contains("read-only")), "{:?}", e.notice);
    }

    #[test]
    fn a_saved_buffer_ends_with_a_newline() {
        let e = Editor::new("a.rs".into(), "one\ntwo", false);
        assert_eq!(e.contents(), "one\ntwo\n");
        // And a file that already ended with one does not grow a second.
        let e = Editor::new("a.rs".into(), "one\ntwo\n", false);
        assert_eq!(e.contents(), "one\ntwo\n");
    }

    #[test]
    fn the_open_file_is_highlighted_and_says_when_it_is_dirty() {
        let mut files = files_fixture();
        let mut b = buf(120, 30);
        let view = View { page: Page::Files, ..Default::default() };
        let sys = SysDto::default();
        let draw_it = |b: &mut Buffer, files: &Files| {
            let scene = Scene { files: Some(files), ..Scene::new(&[], &sys) };
            draw(b, 120, 30, &scene, &view, &Theme::default());
            (0..30).map(|y| text_of(b, y)).collect::<Vec<_>>().join("\n")
        };

        let joined = draw_it(&mut b, &files);
        assert!(joined.contains("fn main()"), "{joined}");
        assert!(joined.contains("e edit"), "the keys should be offered:\n{joined}");
        assert!(!joined.contains("src/main.rs *"), "a fresh buffer is not dirty:\n{joined}");

        // `fn` is a keyword and `main` is not, so they must be different
        // colours — the whole point of highlighting here.
        let row = (0..30).find(|y| text_of(&b, *y).contains("fn main()")).expect("no code row");
        let line = text_of(&b, row);
        // Column, not byte offset: the row is full of multi-byte box-drawing
        // characters, so `find` lands well past the text it matched.
        let at = line.find("fn main()").unwrap();
        let col = line[..at].chars().count() as u16;
        let fg = |x: u16| b.cell((x, row)).unwrap().fg;
        assert_eq!(b.cell((col, row)).unwrap().symbol(), "f", "column arithmetic is off");
        assert_ne!(fg(col), fg(col + 3), "`fn` and `main` came out the same colour");

        files.open.as_mut().unwrap().touch();
        let joined = draw_it(&mut b, &files);
        assert!(joined.contains("src/main.rs *"), "an unsaved buffer must say so:\n{joined}");
    }

    /// Two hunks in one file, far enough apart that git prints them separately.
    /// The shape the whole of partial staging turns on.
    const TWO_HUNKS: &str = "\
diff --git a/a.txt b/a.txt
index 1111111..2222222 100644
--- a/a.txt
+++ b/a.txt
@@ -1,5 +1,5 @@
 line1
-line2
+CHANGED-EARLY
 line3
 line4
 line5
@@ -16,5 +16,5 @@
 line16
 line17
-line18
+CHANGED-LATE
 line19
 line20
";

    fn unstaged() -> DiffView {
        DiffView::new(DiffKind::Unstaged { path: Some("a.txt".into()) }, TWO_HUNKS)
    }

    #[test]
    fn the_rows_on_screen_point_back_into_the_patch() {
        let d = unstaged();
        // Every line row has an anchor; the file card, its rule and the hunk
        // separators have none.
        for (i, row) in d.rows.iter().enumerate() {
            let anchored = d.anchors[i].is_some();
            let is_line = matches!(row, DiffRow::Line { .. });
            assert_eq!(anchored, is_line, "row {i} ({row:?}) anchored={anchored}");
        }
        // And an anchor names a line that really is in that hunk.
        for (f, h, l) in d.anchors.iter().flatten().copied() {
            assert!(d.patch.files[f].hunks[h].lines.get(l).is_some(), "dangling anchor");
        }
    }

    /// Staging the second hunk must send *only* the second hunk. This is the
    /// feature: a file with one finished change and one debug line should not
    /// have to be staged whole.
    #[test]
    fn staging_the_second_hunk_sends_only_the_second_hunk() {
        let mut d = unstaged();
        assert_eq!(d.patch.hunk_count(), 2, "{:?}", d.rows);
        d.step_hunk(1);
        assert_eq!(d.cursor, DiffCursor { file: 0, hunk: 1 });

        let (patch, target, reverse) = d.selection(false).expect("nothing to apply");
        assert_eq!(target, ApplyTarget::Index);
        assert!(!reverse, "an unstaged diff goes into the index forwards");
        assert!(patch.contains("CHANGED-LATE"), "the chosen hunk is missing:\n{patch}");
        assert!(!patch.contains("CHANGED-EARLY"), "the other hunk leaked in:\n{patch}");
        // And it is a valid one-hunk patch, not a slice of text.
        assert_eq!(Patch::parse(&patch).hunk_count(), 1, "{patch}");
    }

    /// Line-select sends the picked lines and nothing else — the case that
    /// proves the `@@` arithmetic, since the unpicked lines have to change the
    /// counts in the header.
    #[test]
    fn line_select_sends_only_the_picked_lines() {
        let mut d = unstaged();
        d.line_select();
        assert_eq!(d.mode, DiffMode::Lines);
        // `+CHANGED-EARLY` and `-line2` are the two changed lines of hunk 0.
        d.pick_line();
        let (patch, ..) = d.selection(false).expect("nothing to apply");
        // One of the pair was picked, so the other must appear as context —
        // dropped `+` lines vanish, dropped `-` lines stay as context because
        // the file being patched still contains them.
        let picked_plus = patch.contains("+CHANGED-EARLY");
        let picked_minus = patch.lines().any(|l| l == "-line2");
        assert!(picked_plus ^ picked_minus, "expected exactly one side:\n{patch}");
        assert!(!patch.contains("CHANGED-LATE"), "the other hunk leaked in:\n{patch}");
    }

    #[test]
    fn a_staged_diff_applies_backwards_and_refuses_to_discard() {
        let mut d = DiffView::new(DiffKind::Staged { path: Some("a.txt".into()) }, TWO_HUNKS);
        let (_, target, reverse) = d.selection(false).expect("nothing to apply");
        assert_eq!(target, ApplyTarget::Index);
        assert!(reverse, "the same key has to unstage on a staged diff");
        // There is no worktree change on this side to throw away, and
        // reverse-applying one would undo an edit the reader can see.
        assert!(d.selection(true).is_none(), "a staged diff must not offer discard");
    }

    #[test]
    fn discarding_reverse_applies_to_the_worktree() {
        let mut d = unstaged();
        let (_, target, reverse) = d.selection(true).expect("nothing to apply");
        assert_eq!(target, ApplyTarget::Worktree);
        assert!(reverse);
    }

    #[test]
    fn a_commit_diff_will_not_stage_anything() {
        let mut d = DiffView::new(
            DiffKind::Commit { id: "abc1234def".into(), summary: "c".into() },
            TWO_HUNKS,
        );
        assert!(d.selection(false).is_none(), "history is not stageable");
        assert!(d.selection(true).is_none());
        assert!(d.notice.is_none(), "a refusal is not an error to report");
        assert_eq!(d.kind.as_ref().unwrap().title(), "commit abc1234 c");
    }

    #[test]
    fn picking_nothing_refuses_rather_than_staging_the_hunk() {
        let mut d = unstaged();
        d.line_select();
        assert!(d.selection(false).is_none());
        assert_eq!(d.notice.as_deref(), Some("no lines picked"));
    }

    /// After staging, the diff is re-read and the hunk that moved is gone. The
    /// cursor was on it, so it has to come back somewhere real.
    #[test]
    fn the_cursor_survives_the_hunk_under_it_disappearing() {
        let mut d = unstaged();
        d.step_hunk(1);
        assert_eq!(d.cursor.hunk, 1);
        // What the daemon would return once the late hunk is in the index.
        let one_hunk = TWO_HUNKS.split("@@ -16,5 +16,5 @@").next().unwrap();
        d.set_patch(one_hunk);
        assert_eq!(d.patch.hunk_count(), 1);
        assert_eq!(d.cursor.hunk, 0, "the cursor walked off the end of the file");
        assert!(d.selection(false).is_some(), "and it can still stage what is left");
    }

    #[test]
    fn an_empty_diff_says_so_instead_of_showing_nothing() {
        let d = DiffView::new(DiffKind::Unstaged { path: None }, "");
        assert_eq!(d.rows, vec![DiffRow::Note("(no differences)".to_string())]);
        assert_eq!(d.patch.hunk_count(), 0);
    }

    /// One card head per file, in place of the four lines git writes above it.
    ///
    /// `diff --git`, `index`, `---` and `+++` are three restatements of the path
    /// and a pair of blob hashes — four rows per file to say what one row says
    /// better, and on a working tree of twenty files that is eighty rows of
    /// nothing between you and the code.
    #[test]
    fn a_file_card_replaces_the_four_lines_git_writes_above_each_file() {
        let d = unstaged();
        assert_eq!(
            d.rows[0],
            DiffRow::File { path: "a.txt".into(), added: 2, removed: 2, note: None, folded: false },
            "the head should carry the path and the counts"
        );
        assert_eq!(d.rows[1], DiffRow::Rule);
        // And git's own header is gone rather than merely reordered.
        for row in &d.rows {
            if let DiffRow::Line { text, .. } | DiffRow::Note(text) = row {
                assert!(!text.starts_with("diff --git"), "the raw header survived: {text:?}");
                assert!(!text.starts_with("index "), "the raw header survived: {text:?}");
            }
        }
    }

    /// The two sides count independently, and getting that wrong is the classic
    /// way a diff view lies: a removed line has no number on the new side
    /// because it is not in the new file, and an added one has none on the old.
    /// Off by one here and every number below the first hunk is wrong.
    #[test]
    fn every_line_wears_the_number_it_has_in_its_own_side() {
        let d = unstaged();
        let numbered: Vec<(Option<usize>, Option<usize>, String)> = d
            .rows
            .iter()
            .filter_map(|r| match r {
                DiffRow::Line { old, new, text, .. } => Some((*old, *new, text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            numbered[..6].to_vec(),
            vec![
                (Some(1), Some(1), "line1".to_string()),
                (Some(2), None, "line2".to_string()),
                (None, Some(2), "CHANGED-EARLY".to_string()),
                (Some(3), Some(3), "line3".to_string()),
                (Some(4), Some(4), "line4".to_string()),
                (Some(5), Some(5), "line5".to_string()),
            ]
        );
        // The second hunk restarts from its own `@@`, not from where the first
        // one left off.
        assert_eq!(numbered[6], (Some(16), Some(16), "line16".to_string()));
        assert_eq!(numbered[8], (Some(18), None, "line18".to_string()));
        assert_eq!(numbered[9], (None, Some(18), "CHANGED-LATE".to_string()));
    }

    /// The numbers are the first thing a narrow body gives up. The GIT page is
    /// the case that needs it: its body is what is left after the refs column,
    /// and a ten-cell gutter there would leave the code unreadable.
    #[test]
    fn the_gutter_gives_up_its_numbers_before_the_text_does() {
        let d = unstaged();
        assert!(d.gutter_w(120) > DIFF_GUTTER_W, "a wide body can afford the numbers");
        assert_eq!(d.gutter_w(20), DIFF_GUTTER_W, "a narrow one draws the marker and nothing else");
        // And the threshold is the floor, not a number picked twice: at exactly
        // enough room for the numbers plus the minimum text, they appear.
        let need = DIFF_GUTTER_W + 2 * 3 + 3 + DIFF_TEXT_MIN_W;
        assert!(d.gutter_w(need) > DIFF_GUTTER_W, "{need} cells is enough");
        assert_eq!(d.gutter_w(need - 1), DIFF_GUTTER_W, "one cell short and they go");
    }

    /// Shutting a file hides its hunks and nothing else. The cursor still names
    /// the hunk it named — folding is a view, not a move — and it still has a
    /// row on screen to be drawn on, which is the file's own head.
    #[test]
    fn folding_a_file_hides_its_hunks_without_moving_the_cursor() {
        let mut d = unstaged();
        let open = d.rows.len();
        d.step_hunk(1);
        let was = d.cursor;

        d.toggle_fold();
        assert_eq!(d.rows.len(), 2, "a shut file is its head and its rule: {:?}", d.rows);
        assert!(d.anchors.iter().all(Option::is_none), "a hidden line kept an anchor");
        assert_eq!(d.cursor, was, "folding moved the cursor");
        assert_eq!(d.cursor_row(), Some(0), "the cursor lost the only row it had left");
        assert!(matches!(d.rows[0], DiffRow::File { folded: true, .. }));

        d.toggle_fold();
        assert_eq!(d.rows.len(), open, "unfolding did not put the hunks back");
        assert_eq!(d.cursor, was);
        // And what it stages is still the hunk it was on before any of this.
        let (patch, ..) = d.selection(false).expect("nothing to apply");
        assert!(patch.contains("CHANGED-LATE"), "{patch}");
    }

    /// Walking into a file you had shut opens it. The alternative is a cursor on
    /// a hunk that is not on screen with `space` about to stage it, which is the
    /// one thing a staging UI must never do.
    #[test]
    fn stepping_into_a_folded_file_opens_it() {
        let two_files = format!(
            "{TWO_HUNKS}diff --git a/b.txt b/b.txt\nindex 3333333..4444444 100644\n\
             --- a/b.txt\n+++ b/b.txt\n@@ -1,1 +1,1 @@\n-old\n+new\n"
        );
        let mut d = DiffView::new(DiffKind::Unstaged { path: None }, &two_files);
        d.cursor = DiffCursor { file: 1, hunk: 0 };
        d.toggle_fold();
        assert!(matches!(d.rows.last(), Some(DiffRow::Rule)), "b.txt should be shut");

        d.cursor = DiffCursor { file: 0, hunk: 0 };
        d.step_hunk(2); // past a.txt's two hunks, into b.txt
        assert_eq!(d.cursor, DiffCursor { file: 1, hunk: 0 });
        assert!(
            d.rows.iter().any(|r| matches!(r, DiffRow::Line { text, .. } if text == "new")),
            "the file the cursor walked into is still shut: {:?}",
            d.rows
        );
    }

    /// The working tree's files are on the GIT page, under the headings the
    /// CHANGES rail uses, and each row answers the rail's own verb for its side
    /// of the index. This is what "stage it where you are reading it" means; the
    /// rail keeps everything it had, and these are the same `ChangeRow`s.
    #[test]
    fn the_refs_list_carries_the_working_trees_files_with_the_rails_verbs() {
        use crate::verbs::GitRow;
        let mut c = changes(0, 0, RepoState::Clean);
        c.staged =
            vec![FileChange { path: "staged.rs".into(), code: "M".into(), added: 3, deleted: 1 }];
        c.conflicted = vec![butai_protocol::api::ConflictFile {
            path: "clash.rs".into(),
            base: true,
            ours: true,
            theirs: true,
        }];
        // A real repository always has these, and they are what the dropped
        // `Commits` heading used to be drawn over.
        c.recent_commits = vec![butai_protocol::api::CommitDto {
            id: "abc1234".into(),
            summary: "a commit".into(),
        }];
        let git = Git::default();
        let rows = ref_rows(&git, Some(&c), Some(SessionId(1)));

        assert!(matches!(rows[0], RefRow::WorkingTree { dirty: 3 }), "{:?}", rows[0]);
        let labels: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                RefRow::Header(h) => Some(*h),
                _ => None,
            })
            .collect();
        // No `Commits`: the whole log is in the box directly below, so those
        // rows are dropped — and the heading has to go with them, or the list
        // carries a label over nothing. A real repository always has recent
        // commits, so this is the ordinary case rather than an edge one.
        assert_eq!(labels, vec!["Conflicts", "Unstaged", "Staged"], "{rows:?}");
        assert!(
            !rows.iter().any(|r| matches!(r, RefRow::Change(ChangeRow::Commit { .. }))),
            "the log is the box below; these would be the same commits twice"
        );

        // The verb each row offers follows from which side it is on — the whole
        // reason the table is keyed off the selection.
        let kinds: Vec<GitRow> = (0..rows.len()).map(|i| ref_row_kind(&rows, i)).collect();
        assert!(kinds.contains(&GitRow::ChangeConflicted), "{kinds:?}");
        assert!(kinds.contains(&GitRow::ChangeUnstaged), "{kinds:?}");
        assert!(kinds.contains(&GitRow::ChangeStaged), "{kinds:?}");
        let verb =
            |kind| crate::verbs::git_row_verbs(kind).iter().map(|v| v.label).collect::<Vec<_>>();
        assert!(verb(GitRow::ChangeUnstaged).contains(&"stage"));
        assert!(verb(GitRow::ChangeStaged).contains(&"unstage"));
        assert!(
            !verb(GitRow::ChangeStaged).contains(&"discard"),
            "there is nothing on disk to lose"
        );
        assert!(verb(GitRow::ChangeConflicted).contains(&"ours"));
        assert!(
            !verb(GitRow::ChangeConflicted).contains(&"stage"),
            "an unmerged file cannot be staged, and offering it advertises a failure"
        );
    }

    /// A clean repository is one row, not three empty headings — and a page with
    /// no workspace at all is still just the refs.
    #[test]
    fn a_clean_working_tree_is_one_row_on_the_git_page() {
        let mut c = changes(0, 0, RepoState::Clean);
        c.unstaged.clear();
        let git = Git::default();
        let rows = ref_rows(&git, Some(&c), Some(SessionId(1)));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(matches!(rows[0], RefRow::WorkingTree { dirty: 0 }));
        assert!(ref_rows(&git, None, None).is_empty());
    }

    /// A rename, a creation and a deletion each say so on the card. The paths
    /// alone cannot: git names the real file on both sides of `diff --git` even
    /// when one side is `/dev/null`, so only the header knows.
    #[test]
    fn a_file_card_says_what_happened_to_the_file_itself() {
        let created = DiffView::new(
            DiffKind::Unstaged { path: None },
            "diff --git a/new.txt b/new.txt\nnew file mode 100644\nindex 0000000..3333333\n\
             --- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,1 @@\n+alpha\n",
        );
        assert_eq!(
            created.rows[0],
            DiffRow::File {
                path: "new.txt".into(),
                added: 1,
                removed: 0,
                note: Some("new file".into()),
                folded: false,
            }
        );

        let moved = DiffView::new(
            DiffKind::Unstaged { path: None },
            "diff --git a/old.txt b/new.txt\nsimilarity index 90%\nrename from old.txt\n\
             rename to new.txt\nindex 1111111..2222222 100644\n--- a/old.txt\n+++ b/new.txt\n\
             @@ -1,1 +1,1 @@\n-a\n+b\n",
        );
        let DiffRow::File { path, note, .. } = &moved.rows[0] else { panic!("not a card") };
        assert_eq!(path, "old.txt -> new.txt", "a rename has to name both ends");
        assert_eq!(note.as_deref(), Some("renamed"));
    }

    #[test]
    fn the_diff_page_marks_the_cursor_hunk_and_the_picked_lines() {
        let mut d = unstaged();
        d.line_select();
        d.pick_line();
        let mut b = buf(120, 30);
        let view = View { page: Page::Diff, ..Default::default() };
        let sys = SysDto::default();
        let scene = Scene { files: None, diff: Some(&d), ..Scene::new(&[], &sys) };
        draw(&mut b, 120, 30, &scene, &view, &Theme::default());
        let rows: Vec<String> = (0..30).map(|y| text_of(&b, y)).collect();
        let joined = rows.join("\n");
        assert!(joined.contains("diff a.txt"), "the box should be titled:\n{joined}");
        assert!(joined.contains("CHANGED-EARLY"), "{joined}");
        // The gutter marks: `#` on a picked line, `|` on the cursor's hunk.
        let gutters: String =
            rows.iter().filter_map(|r| r.chars().find(|c| *c == '#' || *c == '>')).collect();
        assert!(gutters.contains('#'), "no picked line was marked:\n{joined}");
        assert!(joined.contains("space pick"), "the hints should follow the mode:\n{joined}");
        // Fixed chrome: the rails do not move between pages. DIFF keeps them on
        // purpose — it is what is *on* the stage, and the CHANGES rail beside it
        // is how you walk to the next file.
        assert!(joined.contains("AGENTS") && joined.contains("CHANGES"), "{joined}");
    }

    #[test]
    fn the_diff_page_never_overruns_its_box() {
        let d = unstaged();
        for cols in [60u16, 80, 120, 200] {
            let mut b = buf(cols, 24);
            let view = View { page: Page::Diff, ..Default::default() };
            let sys = SysDto::default();
            let scene = Scene { files: None, diff: Some(&d), ..Scene::new(&[], &sys) };
            draw(&mut b, cols, 24, &scene, &view, &Theme::default());
            for y in 0..24 {
                assert!(text_of(&b, y).chars().count() <= cols as usize, "overran at {cols}");
            }
        }
    }

    fn stack(label: &str, workdir: &str, containers: &[(&str, &str)]) -> StackDto {
        StackDto {
            label: label.into(),
            project: label.into(),
            workdir: workdir.into(),
            running: containers.iter().filter(|(_, s)| *s == "running").count(),
            total: containers.len(),
            containers: containers
                .iter()
                .map(|(n, s)| butai_protocol::api::ContainerDto {
                    name: (*n).into(),
                    state: (*s).into(),
                })
                .collect(),
        }
    }

    fn sys_with(stacks: Vec<StackDto>) -> SysDto {
        SysDto { stacks, ..SysDto::default() }
    }

    /// The page is a workbench view, not a machine inspector: when anything is
    /// this project's, everything else goes.
    #[test]
    fn the_docker_page_keeps_this_projects_stacks_and_drops_the_rest() {
        let sys = sys_with(vec![
            stack("elsewhere", "/other", &[("e-1", "running")]),
            stack("mine", "/proj/app", &[("m-1", "running")]),
        ]);
        let stacks = project_stacks(&sys, "/proj/app");
        assert_eq!(stacks.len(), 1, "an unrelated stack should not be listed");
        assert_eq!(stacks[0].dto.label, "mine");
        assert!(stacks[0].mine);

        // A stack whose workdir is *above* the workspace counts as ours: a
        // compose file at the repo root serves a workspace opened in a subdir.
        let stacks = project_stacks(&sys, "/proj/app/crates/thing");
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[0].dto.label, "mine");

        // And with nothing of ours, the page shows what there is rather than
        // being mysteriously empty.
        let stacks = project_stacks(&sys, "/somewhere/else");
        assert_eq!(stacks.len(), 2, "the fallback should list everything");
        assert!(stacks.iter().all(|s| !s.mine));
    }

    #[test]
    fn a_stopped_stack_is_not_listed() {
        let sys = sys_with(vec![
            stack("up", "", &[("a", "running")]),
            stack("down", "", &[("b", "exited")]),
        ]);
        let stacks = project_stacks(&sys, "/anywhere");
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[0].dto.label, "up");
    }

    /// A one-container stack is its own header. Listing the container under it
    /// would make every standalone container two identical rows.
    #[test]
    fn a_standalone_container_is_one_row_and_a_compose_project_is_several() {
        let sys = sys_with(vec![
            stack("alone", "", &[("alone", "running")]),
            stack("app", "", &[("app-web-1", "running"), ("app-db-1", "exited")]),
        ]);
        let stacks = project_stacks(&sys, "/anywhere");
        let rows = docker_rows(&stacks);
        assert_eq!(
            rows,
            vec![
                DockerRow::Stack(0),
                DockerRow::Stack(1),
                DockerRow::Container { stack: 1, name: "app-web-1", running: true },
                DockerRow::Container { stack: 1, name: "app-db-1", running: false },
            ]
        );
    }

    /// That one row is the container, so it wears the container's dot. Without
    /// it, a machine of standalone containers was a page of bare labels whose
    /// state you could only read off the status column — and the web client has
    /// always drawn the dot there, so the TUI was the odd one out.
    #[test]
    fn a_standalone_containers_row_wears_its_status_dot() {
        let sys = sys_with(vec![
            stack("alone", "/proj", &[("alone", "running")]),
            stack("app", "/proj", &[("app-web-1", "running"), ("app-db-1", "exited")]),
        ]);
        let mut b = buf(160, 30);
        let view = View { page: Page::Docker, ..Default::default() };
        let docker = Docker::default();
        let scene = Scene { docker: Some(&docker), ..Scene::new(&[], &sys) };
        draw(&mut b, 160, 30, &scene, &view, &Theme::default());
        let screen: Vec<String> = (0..30).map(|y| text_of(&b, y)).collect();
        let row = |needle: &str| {
            screen
                .iter()
                .find(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("no row holding {needle:?}:\n{}", screen.join("\n")))
                .clone()
        };
        // Columns, not byte offsets: the borders left of the label are multibyte.
        let col = |row: &str, ch: char| row.chars().position(|c| c == ch);

        let alone = row("● alone");
        let compose = row("▾ app");
        let child = row("app-web-1");
        assert!(alone.contains("● alone"), "the standalone row needs its dot: {alone:?}");
        // Both markers are two cells, so the two kinds of header line up, and a
        // container listed under its project still sits one column further in.
        assert_eq!(col(&alone, '●'), col(&compose, '▾'), "{alone:?} / {compose:?}");
        assert_eq!(
            col(&child, '●').zip(col(&alone, '●')).map(|(c, h)| c - h),
            Some(1),
            "a child container should be indented past its project: {child:?}"
        );
    }

    #[test]
    fn the_docker_page_lists_stacks_beside_a_logs_column() {
        let sys = sys_with(vec![stack(
            "app",
            "/proj",
            &[("app-web-1", "running"), ("app-db-1", "running")],
        )]);
        let mut b = buf(160, 30);
        let view = View { page: Page::Docker, ..Default::default() };
        let docker = Docker { sel: 1, ..Docker::default() };
        let scene = Scene { docker: Some(&docker), ..Scene::new(&[], &sys) };
        draw(&mut b, 160, 30, &scene, &view, &Theme::default());
        let joined: String = (0..30).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("DOCKER"), "{joined}");
        assert!(joined.contains("app-web-1"), "containers should be listed:\n{joined}");
        assert!(joined.contains("up"), "a fully-running stack says up:\n{joined}");
        assert!(joined.contains("enter follow"), "the actions should be offered:\n{joined}");
        // DOCKER owns the whole band: a container's logs have nothing to do with
        // this workspace's agents or its diff, and the logs column was what the
        // rails beside it were starving. The tab bar stays, and with it the
        // spaces button — which is how you leave.
        assert!(
            !joined.contains("AGENTS") && !joined.contains("CHANGES"),
            "the workspace rails should be gone:\n{joined}"
        );
        assert!(
            joined.contains(&spaces_label(&view)),
            "the spaces button is how you leave:\n{joined}"
        );
    }

    #[test]
    fn the_docker_page_never_overruns_its_box() {
        let sys = sys_with(vec![stack(
            "a-very-long-compose-project-name",
            "/proj",
            &[("a-very-long-container-name-1", "running")],
        )]);
        let docker = Docker::default();
        for cols in [60u16, 80, 120, 200] {
            let mut b = buf(cols, 24);
            let view = View { page: Page::Docker, ..Default::default() };
            let scene = Scene { docker: Some(&docker), ..Scene::new(&[], &sys) };
            draw(&mut b, cols, 24, &scene, &view, &Theme::default());
            for y in 0..24 {
                assert!(text_of(&b, y).chars().count() <= cols as usize, "overran at {cols}");
            }
        }
    }

    /// The pane is sized to the logs column, not to the whole stage. This is
    /// the measurement that crosses the wire, so getting it wrong sends frames
    /// the wrong shape.
    #[test]
    fn the_docker_page_sizes_the_pane_to_its_logs_column() {
        let docker = View { page: Page::Docker, ..Default::default() };
        let band = page_geom(120, 40, &docker).stage_box;
        let logs = stage_rect(120, 40, &docker);
        // Measured against the band DOCKER is actually drawn in, not against
        // WORK's stage: DOCKER owns the whole width now, so its logs column is
        // *wider* than the stage between the rails, and comparing the two would
        // assert the opposite of what this is guarding.
        assert!(logs.width < band.width, "the list column should have taken some width");
        assert!(logs.x > band.x, "the pane starts after the list");
        assert!(logs.height < band.height, "the action-hint row should have taken a row");
        // And it stays inside the band at every width the rails allow.
        for cols in [60u16, 80, 120, 200] {
            let geom = page_geom(cols, 40, &docker);
            let r = stage_rect(cols, 40, &docker);
            assert!(r.x >= geom.stage_box.x, "at {cols}");
            assert!(r.x + r.width <= geom.stage_box.x + geom.stage_box.width, "at {cols}");
        }
    }

    /// The caret is counted in characters and the string is indexed in bytes.
    /// Mixing the two panics on the first accented character someone types
    /// into a commit message — which is the first thing a non-English commit
    /// message contains.
    #[test]
    fn a_prompt_edits_by_character_not_by_byte() {
        let mut p = PromptOverlay {
            title: "COMMIT".into(),
            text: String::new(),
            cursor: 0,
            kind: PromptKind::Commit { all: false },
            subtitle: None,
        };
        for c in "héllo wörld".chars() {
            p.insert(c);
        }
        assert_eq!(p.text, "héllo wörld");
        assert_eq!(p.cursor, 11, "the caret counts characters, not bytes");

        p.backspace();
        assert_eq!(p.text, "héllo wörl");
        p.to_start();
        p.delete();
        assert_eq!(p.text, "éllo wörl", "delete takes the character after the caret");
        p.move_cursor(1);
        p.insert('X');
        assert_eq!(p.text, "éXllo wörl");

        // The caret never leaves the string.
        p.move_cursor(-100);
        assert_eq!(p.cursor, 0);
        p.backspace();
        assert_eq!(p.text, "éXllo wörl", "backspace at the start is a no-op");
        p.move_cursor(100);
        assert_eq!(p.cursor, p.text.chars().count());
        p.delete();
        assert_eq!(p.text, "éXllo wörl", "delete at the end is a no-op");
    }

    #[test]
    fn a_confirm_opens_on_the_safe_answer() {
        let c = ConfirmOverlay {
            title: "DISCARD".into(),
            header: "throw away changes to a.rs".into(),
            yes: false,
            kind: ConfirmKind::Discard { path: "a.rs".into() },
        };
        assert!(!c.yes, "the box must not open on the answer that destroys work");

        let mut b = buf(100, 24);
        let view = View { overlay: Some(Overlay::Confirm(c)), ..Default::default() };
        draw_overlay_layer(&mut b, 100, 24, &view, &Theme::default());
        let joined: String = (0..24).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("DISCARD"), "{joined}");
        assert!(joined.contains("throw away changes to a.rs"), "{joined}");
        assert!(joined.contains("yes") && joined.contains("no"), "{joined}");
    }

    #[test]
    fn a_prompt_draws_its_text_and_what_it_is_about() {
        let mut b = buf(100, 24);
        let view = View {
            overlay: Some(Overlay::Prompt(PromptOverlay {
                title: "COMMIT".into(),
                text: "fix the thing".into(),
                cursor: 3,
                kind: PromptKind::Commit { all: false },
                subtitle: Some("2 staged file(s)".into()),
            })),
            ..Default::default()
        };
        draw_overlay_layer(&mut b, 100, 24, &view, &Theme::default());
        let joined: String = (0..24).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("COMMIT"), "{joined}");
        assert!(joined.contains("fix the thing"), "{joined}");
        assert!(joined.contains("2 staged file(s)"), "the subtitle is the check:\n{joined}");
    }

    /// The rail's rows are one list, headings included, and the cursor indexes
    /// it. If drawing and dispatch disagreed about what row 3 is, Enter would
    /// open the wrong diff.
    #[test]
    fn the_changes_rail_is_one_list_with_its_headings_in_it() {
        let mut c = changes(0, 0, RepoState::Clean);
        c.staged = vec![FileChange { path: "b.rs".into(), code: "A".into(), added: 5, deleted: 0 }];
        c.recent_commits = vec![CommitDto { id: "abcdef1234".into(), summary: "first".into() }];
        let rows = change_rows(&c);
        assert_eq!(
            rows,
            vec![
                ChangeRow::Header("Unstaged"),
                ChangeRow::File { change: &c.unstaged[0], staged: false },
                ChangeRow::Header("Staged"),
                ChangeRow::File { change: &c.staged[0], staged: true },
                ChangeRow::Header("Commits"),
                ChangeRow::Commit { id: "abcdef1234", summary: "first" },
            ]
        );
        // An empty section contributes no heading, so the indices stay tight.
        c.staged.clear();
        assert_eq!(change_rows(&c).len(), 4);
    }

    /// `clamp` panics when its low bound exceeds its high one, and on a short
    /// band `height / 2` falls under `GIT_REFS_MIN_H`. Written with the floor
    /// check *after* the clamp this crashed the TUI out of raw mode on any
    /// terminal under 14 rows — and every route onto the page reaches here, so
    /// a click, a keypress and a resize all did it too.
    #[test]
    fn the_git_columns_survive_a_short_terminal() {
        for h in 0..40u16 {
            let c = git_columns(LRect::new(0, 1, 100, h), None);
            assert_eq!(c.refs_box.height + c.hist_box.height, h, "at height {h}");
            // Below the two floors REFS yields entirely rather than shrinking
            // into a box with no rows in it.
            if h < GIT_REFS_MIN_H + GIT_HIST_MIN_H {
                assert_eq!(c.refs_box.height, 0, "REFS did not yield at height {h}");
            } else {
                assert!(c.refs_box.height >= GIT_REFS_MIN_H, "at height {h}");
            }
        }
    }

    /// A branch checked out in a worktree with a long directory name puts a
    /// marker wider than the column on the row. Subtracting that from the right
    /// edge underflowed: a panic in debug, a vanished marker in release.
    #[test]
    fn a_long_worktree_marker_does_not_underflow_the_column() {
        use butai_protocol::api::{BranchDto, BranchesDto};
        let git = Git {
            branches: Some(BranchesDto {
                current: Some("main".into()),
                branches: vec!["main".into(), "spike".into()],
                entries: vec![
                    BranchDto {
                        name: "main".into(),
                        remote: false,
                        upstream: None,
                        ahead: 0,
                        behind: 0,
                        tip: "0".repeat(40),
                    },
                    BranchDto {
                        name: "spike".into(),
                        remote: false,
                        upstream: None,
                        ahead: 0,
                        behind: 0,
                        tip: "1".repeat(40),
                    },
                ],
            }),
            worktrees: vec![WorktreeDto {
                path: "/x/butai-refactor-client-daemon-boundary-and-then-some".into(),
                branch: Some("spike".into()),
                head: "1".repeat(40),
                is_main: false,
                detached: false,
                locked: false,
                prunable: false,
                workspace: None,
            }],
            loaded: true,
            ..Git::default()
        };
        // The narrowest column the page will ever draw.
        let mut b = buf(60, 30);
        let cols = git_columns(LRect::new(0, 1, 50, 28), None);
        let view = View { page: Page::Git, focus: Focus::Refs, ..View::default() };
        draw_git_refs(&mut b, &cols, &git, None, None, &view, &Theme::default());
    }

    /// The list offset is derived from the cursor, so walking past the last
    /// visible row scrolls rather than losing the highlight off the bottom.
    /// Stored separately, `j` moved a selection nobody could see and `Enter`
    /// opened a commit that was not on screen.
    #[test]
    fn the_history_cursor_stays_on_screen() {
        let rows = 6u16;
        // Cursor above the fold: the list has not moved.
        assert_eq!(first_visible(0, rows), 0);
        assert_eq!(first_visible(5, rows), 0);
        // Past it: the offset follows, keeping the cursor on the last row.
        assert_eq!(first_visible(6, rows), 1);
        assert_eq!(first_visible(199, rows), 194);
        assert!(199 - first_visible(199, rows) < rows as usize, "cursor off screen");
    }

    #[test]
    fn a_tab_that_wants_you_is_marked() {
        let mut b = buf(100, 24);
        let tabs = [WorkspaceSummary {
            checkout: None,
            id: SessionId(1),
            name: "webapp".into(),
            cwd: "/tmp".into(),
            agents: 1,
            waiting: 1,
            working: 0,
            finished: 0,
            questions: 1,
            exited: 0,
            unread: 0,
            processes: 0,
            changes: 0,
            conflicts: 0,
            repo_state: RepoState::Clean,
            attached_clients: 1,
            autostart: Vec::new(),
        }];
        let tabs = [Tab::new(&tabs[0], None, true)];
        draw(
            &mut b,
            100,
            24,
            &scene(&tabs, None, &SysDto::default(), &[]),
            &View::default(),
            &Theme::default(),
        );
        let bar = text_of(&b, 0);
        assert!(bar.contains("1:webapp"), "{bar}");
        assert!(bar.contains('!'), "an attention tab should carry a marker: {bar}");
    }

    /// **The width is the assertion.** A chip that grew when its machine went
    /// away would slide every chip to its right, and `tab_close_span` measures
    /// this same string to find the `[x]` — so a wider label puts the close
    /// button's hit box off the button, on the one row where a stray click
    /// closes a workspace.
    #[test]
    fn a_chip_keeps_its_width_when_its_machine_goes_away() {
        let s = ws_summary("proj");
        for active in [false, true] {
            let up = tab_label(0, &Tab::new(&s, None, true), active);
            let down = tab_label(0, &Tab::new(&s, None, false), active);
            assert_eq!(
                up.chars().count(),
                down.chars().count(),
                "active={active}: {up:?} vs {down:?}"
            );
            assert!(!up.contains(TAB_AWAY_MARK), "a live chip carries no marker: {up:?}");
            assert!(down.contains(TAB_AWAY_MARK), "a downed chip carries one: {down:?}");
        }
    }

    /// A workspace on a machine that is not answering keeps its `!` — something
    /// *was* waiting there — but stops being painted as a summons.
    ///
    /// **The `!` cannot go.** It is two columns of the label, and dropping it
    /// would narrow the chip the moment a laptop closed, which is the strip-slide
    /// that [`a_chip_keeps_its_width_when_its_machine_goes_away`] exists to
    /// prevent. So staleness is said by the leading marker and by taking the
    /// urgent colour away, and this reads both off the painted cells — the
    /// character and the colour are decided in two different places.
    #[test]
    fn a_downed_chip_stops_being_painted_as_a_summons() {
        let mut s = ws_summary("webapp");
        s.waiting = 1;
        s.questions = 1;
        let theme = Theme::default();
        // On BOOTH, so no workspace chip is the active one — the active chip is
        // painted on `accent` and would answer a different question.
        let painted = |live: bool| {
            let tabs = [Tab::new(&s, None, live)];
            let mut b = buf(100, 24);
            draw(
                &mut b,
                100,
                24,
                &scene(&tabs, None, &SysDto::default(), &[]),
                &View { page: Page::Booth, ..Default::default() },
                &theme,
            );
            let row = text_of(&b, 0);
            let at = row.find("1:webapp").expect("no chip on the bar") as u16;
            (row, b.cell((at, 0)).expect("chip cell").fg)
        };
        let (up, up_fg) = painted(true);
        assert!(up.contains("webapp !"), "a live tab with a question marks it: {up}");
        assert_eq!(up_fg, theme.danger, "and paints it as urgent");

        let (away, away_fg) = painted(false);
        assert!(away.contains("webapp !"), "the chip must not narrow when it goes away: {away}");
        assert_ne!(away_fg, theme.danger, "a downed tab kept its urgent colour: {away}");
        assert!(away.contains(TAB_AWAY_MARK), "and it must say it is away: {away}");
    }

    /// The notice names the machine and says how long — and only claims there is
    /// a last frame behind it when there is one. A stage opened straight onto a
    /// machine that is already down has nothing behind the card, and pointing at
    /// it would send someone looking for a screen that was never drawn.
    #[test]
    fn the_stage_notice_says_who_went_away_and_for_how_long() {
        let with = StageDown { host: Some("gpu-box"), secs: 12, has_frame: true };
        let lines: Vec<String> = stage_down_lines(&with, 0).into_iter().map(|(s, _)| s).collect();
        let text = lines.join(" | ");
        assert!(text.contains("gpu-box went away"), "{text}");
        assert!(text.contains("12s"), "the age is the point of the notice: {text}");
        assert!(text.contains("last frame"), "{text}");

        // The local daemon has no host to name, and "localhost went away" is a
        // stranger sentence than the situation deserves.
        let local = StageDown { host: None, secs: 3, has_frame: false };
        let text: String =
            stage_down_lines(&local, 0).into_iter().map(|(s, _)| s).collect::<Vec<_>>().join(" | ");
        assert!(text.contains("the daemon went away"), "{text}");
        assert!(!text.contains("last frame"), "there is nothing behind this one: {text}");
    }

    /// Minutes and hours, because "down 4s" and "down 2h10m" call for completely
    /// different reactions and a notice that flattened both to "a while" would
    /// answer neither.
    #[test]
    fn the_age_stays_readable_as_it_grows() {
        assert_eq!(down_for(4), "4s");
        assert_eq!(down_for(59), "59s");
        assert_eq!(down_for(60), "1m00s");
        assert_eq!(down_for(3599), "59m59s");
        assert_eq!(down_for(3600), "1h00m");
        assert_eq!(down_for(7 * 3600 + 25 * 60), "7h25m");
    }

    /// The notice covers the pane's cells and dims the rest of them, so what is
    /// left on the stage is legibly a photograph rather than a live screen.
    #[test]
    fn the_notice_dims_the_frame_it_covers_and_names_the_machine() {
        let view = View { page: Page::Agents, ..Default::default() };
        let (cols, rows) = (120u16, 40u16);
        let area = stage_rect(cols, rows, &view);
        let mut b = buf(cols, rows);
        // A pane's worth of live-looking text, in a colour that is not `faint`.
        let theme = Theme::default();
        for y in area.y..area.y + area.height {
            put_str(
                &mut b,
                area.x,
                y,
                &"x".repeat(area.width as usize),
                cols,
                Pen { fg: theme.ok, bg: theme.ground, bold: true },
            );
        }
        let down = StageDown { host: Some("gpu-box"), secs: 5, has_frame: true };
        draw_stage_down(&mut b, area, &down, &theme, 0);

        let text: String =
            (area.y..area.y + area.height).map(|y| text_of(&b, y)).collect::<Vec<_>>().join("\n");
        assert!(text.contains("gpu-box went away"), "the notice is not on the stage:\n{text}");
        // The corners are far from the centred card, so they are the surviving
        // frame — and they must have stopped looking live.
        let corner = b.cell((area.x, area.y)).expect("stage corner");
        assert_eq!(corner.symbol(), "x", "the last frame was cleared instead of kept");
        assert_eq!(corner.fg, theme.faint, "the last frame was left looking live");
    }

    /// `[prompts]` is drawn in the slot `[resize]` had, and the hit test
    /// reports it at the columns it is drawn at.
    #[test]
    fn the_footer_draws_prompts_where_layout_was() {
        let (cols, rows) = (160, 40);
        let sys = SysDto::default();
        let view = View::default();
        let mut b = buf(cols, rows);
        draw_all(&mut b, cols, rows, &scene(&[], None, &sys, &[]), &view, &Theme::default());
        let y = Geom::compute(cols, rows, false, view.geom, system_h_wanted(&view.gauges)).footer.y;
        let footer = text_of(&b, y);
        assert!(footer.ends_with("[prompts] [detach] [help] [settings]"), "{footer:?}");
        assert!(!footer.contains("[resize]"), "{footer:?}");

        let (label, start, end) = footer_button_spans(cols)[0];
        assert_eq!(label, "[prompts]");
        assert_eq!(start, cols - FOOTER_BUTTONS.len() as u16);
        let drawn: String =
            (start..end).filter_map(|x| b.cell((x, y)).map(|c| c.symbol().to_string())).collect();
        assert_eq!(drawn, "[prompts]");
    }

    fn sample_prompts() -> Vec<crate::config::PromptTemplate> {
        let p = |name: &str, text: &str| crate::config::PromptTemplate {
            name: name.into(),
            text: text.into(),
            ..Default::default()
        };
        vec![
            p("review this diff", "Review the staged diff for bugs, risky changes and missing tests."),
            p("write tests for", "Write focused unit tests for the function under the cursor.\nCover the edge cases."),
            p("explain the error", "Explain this error, its likely cause and the smallest fix:"),
            p("summarize the PR", "Summarize this PR for a reviewer: what changed, why, and what to check."),
        ]
    }

    /// The picker lists each template by name with a preview, then the save row.
    #[test]
    fn the_prompts_picker_lists_names_previews_and_the_save_row() {
        let Overlay::List(list) = prompts_overlay(&sample_prompts(), 0) else { panic!() };
        assert_eq!(list.kind, ListKind::Prompts);
        assert_eq!(list.items.len(), 5);
        assert!(list.items[1].starts_with("write tests for  "), "{:?}", list.items[1]);
        // A text that goes on past its row, or onto a second line, ends in `…`.
        assert!(list.items[1].ends_with('…'), "the cut is not shown: {:?}", list.items[1]);
        assert_eq!(list.items[4], PROMPT_NEW_LABEL);
        assert_eq!(list.values.as_ref().unwrap()[4], PROMPT_NEW);
        // An empty library still has its way in.
        let Overlay::List(empty) = prompts_overlay(&[], 3) else { panic!() };
        assert_eq!((empty.items.len(), empty.sel), (1, 0));
    }

    /// A remembered page width is clamped when it is read, the way the rails'
    /// are: to the column's own floor and a sane ceiling, never ignored.
    #[test]
    fn remembered_page_widths_clamp_on_load() {
        use crate::config::UiConfig;
        assert_eq!(page_widths_from_config(&UiConfig::default()), PageWidths::default());
        let silly = UiConfig {
            booth_fleet: Some(1),
            booth_compute: Some(9000),
            docker_list: Some(0),
            git_list: Some(5),
            ..Default::default()
        };
        let w = page_widths_from_config(&silly);
        assert_eq!(w.booth.fleet, Some(BOOTH_FLEET_MIN_W));
        assert_eq!(w.booth.compute, Some(PAGE_LIST_MAX_W));
        assert_eq!(w.docker, Some(TREE_MIN_W));
        assert_eq!(w.git, Some(GIT_LIST_MIN_W));

        // And a remembered width on a terminal too small for it is still fitted
        // at draw time: the stage keeps its floor.
        let view = View { page: Page::Booth, booth_w: w.booth, ..Default::default() };
        let g = page_geom(100, 30, &view);
        let c = booth_columns_of(100, &g, &view);
        assert!(c.stage_box.width >= MIN_STAGE_W, "{:?}", c.stage_box);
    }
}
