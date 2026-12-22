//! `patchbay trace …` and `patchbay source …`: follow a signal through
//! the whole rig, and name the channels that belong together.
//!
//! `trace "Acoustic guitar"` prints both ways from every channel of that
//! source; `trace galaxy32/LINE_OUT0:1 --up` what a monitor output is
//! made of; `trace --problems` every connection that is broken.
//!
//! A channel is an id (`galaxy32/ADAT_IN0:1`, `host/REAPER:in1`), a name
//! (`Kick In`), or any part of either; a source is its name.
//!
//! Agent contract: `--json` prints one JSON document: a [`TraceReport`],
//! the broken edges, or the source(s).

use std::collections::BTreeSet;
use std::fmt::Write as _;

use clap::{Args, Subcommand};
use patchbay::proto::{
    Direction, FlowGraph, FlowIndex, PatchbayServiceClient, SignalSource, SourceMember, ends,
    faults, next_source_color, trace as walk,
};
use serde::Serialize;

use crate::ok_or_msg;

#[derive(Args)]
pub struct TraceArgs {
    /// A source, a channel id, a channel name, or part of one.
    #[arg(required_unless_present = "problems")]
    query: Option<String>,
    /// Only what feeds it.
    #[arg(long, conflicts_with = "down")]
    up: bool,
    /// Only where it goes.
    #[arg(long)]
    down: bool,
    /// Every broken connection in the rig instead.
    #[arg(long, conflicts_with_all = ["query", "up", "down"])]
    problems: bool,
    /// Scan the Dante network first (seconds) instead of using the last
    /// scan.
    #[arg(long)]
    rescan: bool,
    /// Trace every match when the name fits several channels.
    #[arg(long)]
    all: bool,
}

#[derive(Subcommand)]
pub enum SourceCmd {
    /// The named sources and their channels.
    List,
    /// Create a source, or replace its channels: `set "Acoustic guitar"
    /// "Mic L=galaxy32/ADAT_IN0:3" "Mic R=galaxy32/ADAT_IN0:4" "DI=Evo DI 1"`.
    /// Changes no routing.
    Set {
        name: String,
        /// `[role=]channel` (an id, or a name that fits one channel).
        #[arg(required = true)]
        channels: Vec<String>,
        /// Which of the eight colours to draw it in (1-8).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=8))]
        color: Option<u32>,
    },
    /// Add channels to a source.
    Add {
        name: String,
        #[arg(required = true)]
        channels: Vec<String>,
    },
    /// Take channels out of a source (by channel or role).
    Remove {
        name: String,
        #[arg(required = true)]
        channels: Vec<String>,
    },
    /// Forget a source. Changes no routing.
    Delete { name: String },
}

/// One hop, as `--json` prints it.
#[derive(Debug, Serialize)]
struct HopOut {
    from: String,
    to: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    stopped: String,
    broken: bool,
}

/// What `trace --json` prints for one direction.
#[derive(Debug, Serialize)]
struct WayOut {
    /// Where the signal starts (up) or ends up (down).
    ends: Vec<String>,
    /// Points only reachable past a mute or a broken connection.
    stopped: Vec<String>,
    hops: Vec<HopOut>,
}

#[derive(Debug, Serialize)]
struct TraceReport {
    from: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    up: Option<WayOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    down: Option<WayOut>,
    notes: Vec<String>,
}

fn id(g: &FlowGraph, at: u32) -> String {
    g.point(at).map(|p| p.id.clone()).unwrap_or_default()
}

fn hop(g: &FlowGraph, edge: &patchbay::proto::FlowEdge) -> HopOut {
    HopOut {
        from: id(g, edge.from),
        to: id(g, edge.to),
        kind: edge.kind.as_str(),
        stopped: edge.stopped.clone(),
        broken: edge.broken,
    }
}

fn way_out(g: &FlowGraph, ix: &FlowIndex, starts: &[u32], way: Direction) -> WayOut {
    let t = walk(g, ix, starts, way);
    WayOut {
        ends: ends(ix, &t, way).into_iter().map(|p| id(g, p)).collect(),
        stopped: t.stopped.iter().map(|p| id(g, *p)).collect(),
        hops: t
            .edges
            .iter()
            .filter_map(|i| g.edges.get(usize::try_from(*i).ok()?))
            .map(|e| hop(g, e))
            .collect(),
    }
}

/// `Evo DI 1  (Galaxy32 · ADAT IN 1-8 · 1)`.
fn describe(g: &FlowGraph, at: u32) -> String {
    let title = g.point(at).map_or("", |p| p.title());
    if title.is_empty() {
        g.place(at)
    } else {
        format!("{title}  ({})", g.place(at))
    }
}

/// The tree from `at`, one hop a line. A point already printed isn't
/// walked again: a mix is reached by both its sides.
struct Tree<'a> {
    g: &'a FlowGraph,
    ix: &'a FlowIndex,
    way: Direction,
    seen: BTreeSet<u32>,
    out: String,
}

impl Tree<'_> {
    fn walk(&mut self, at: u32, depth: usize) {
        if !self.seen.insert(at) {
            return;
        }
        for i in self.ix.next(at, self.way) {
            let Some(e) = usize::try_from(*i).ok().and_then(|i| self.g.edges.get(i)) else {
                continue;
            };
            let (next, arrow) = match self.way {
                Direction::Up => (e.from, "←"),
                Direction::Down => (e.to, "→"),
            };
            let stop = match (e.stopped.is_empty(), e.broken) {
                (true, _) => String::new(),
                (false, false) => format!("  ⏸ {}", e.stopped),
                (false, true) => format!("  ✗ {}", e.stopped),
            };
            let again = if self.seen.contains(&next) && !self.ix.next(next, self.way).is_empty() {
                "  (above)"
            } else {
                ""
            };
            let _ = writeln!(
                self.out,
                "{:indent$}{arrow} {}  [{}]{stop}{again}",
                "",
                describe(self.g, next),
                e.kind.as_str(),
                indent = depth.saturating_mul(2)
            );
            self.walk(next, depth.saturating_add(1));
        }
    }
}

fn render(g: &FlowGraph, ix: &FlowIndex, starts: &[u32], ways: &[Direction]) -> String {
    let mut out = String::new();
    for start in starts {
        let _ = writeln!(out, "{}  {}", describe(g, *start), id(g, *start));
        if let Some(p) = g.point(*start).filter(|p| !p.problem.is_empty()) {
            let _ = writeln!(out, "  ✗ {}", p.problem);
        }
        for way in ways {
            let word = match way {
                Direction::Up => "comes from",
                Direction::Down => "goes to",
            };
            if ix.next(*start, *way).is_empty() {
                let _ = writeln!(out, "  {word}: nothing Patchbay can see");
                continue;
            }
            let _ = writeln!(out, "  {word}:");
            let mut tree = Tree {
                g,
                ix,
                way: *way,
                seen: BTreeSet::new(),
                out: String::new(),
            };
            tree.walk(*start, 2);
            out.push_str(&tree.out);
        }
    }
    out
}

pub async fn trace(c: &PatchbayServiceClient, args: TraceArgs, json: bool) -> eyre::Result<()> {
    let g = ok_or_msg(c.flow_graph(args.rescan).await)?;
    if args.problems {
        return problems(&g, json);
    }
    let query = args.query.unwrap_or_default();
    let starts = g.find(&query);
    if starts.is_empty() {
        eyre::bail!("nothing in the rig matches '{query}' (try part of a name, or `source list`)");
    }
    if starts.len() > 1 && !args.all && g.source(&query).is_none() {
        let mut some: Vec<String> = starts
            .iter()
            .take(20)
            .map(|p| format!("  {}  {}", id(&g, *p), describe(&g, *p)))
            .collect();
        if starts.len() > some.len() {
            some.push(format!(
                "  … {} more",
                starts.len().saturating_sub(some.len())
            ));
        }
        eyre::bail!(
            "'{query}' fits {} channels; name one, or --all:\n{}",
            starts.len(),
            some.join("\n")
        );
    }
    let ix = FlowIndex::new(&g);
    let ways: &[Direction] = match (args.up, args.down) {
        (true, _) => &[Direction::Up],
        (_, true) => &[Direction::Down],
        _ => &[Direction::Up, Direction::Down],
    };
    if json {
        let out = |way| ways.contains(&way).then(|| way_out(&g, &ix, &starts, way));
        let report = TraceReport {
            from: starts.iter().map(|p| id(&g, *p)).collect(),
            up: out(Direction::Up),
            down: out(Direction::Down),
            notes: g.notes.clone(),
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    print!("{}", render(&g, &ix, &starts, ways));
    for n in &g.notes {
        println!("note: {n}");
    }
    Ok(())
}

fn problems(g: &FlowGraph, json: bool) -> eyre::Result<()> {
    let broken: Vec<_> = faults(g).collect();
    if json {
        let hops: Vec<HopOut> = broken.iter().map(|e| hop(g, e)).collect();
        println!("{}", serde_json::to_string_pretty(&hops)?);
        return Ok(());
    }
    if broken.is_empty() {
        println!("no broken connections");
    }
    for e in &broken {
        println!("✗ {}: {}", describe(g, e.to), e.stopped);
    }
    for n in &g.notes {
        println!("note: {n}");
    }
    Ok(())
}

/// `[role=]channel` → a member. The channel may be an id nothing is
/// connected to (it isn't in the graph then) or a name that fits one.
fn member(g: &FlowGraph, arg: &str) -> eyre::Result<SourceMember> {
    let (role, channel) = arg
        .split_once('=')
        .map_or(("", arg), |(r, c)| (r.trim(), c.trim()));
    let point = match g.find(channel).as_slice() {
        [one] => id(g, *one),
        [] if channel.contains('/') && channel.contains(':') => channel.to_owned(),
        [] => eyre::bail!("no channel matches '{channel}'"),
        many => {
            let some: Vec<String> = many
                .iter()
                .take(8)
                .map(|p| format!("  {}  {}", id(g, *p), describe(g, *p)))
                .collect();
            eyre::bail!(
                "'{channel}' fits {} channels; use an id:\n{}",
                many.len(),
                some.join("\n")
            )
        }
    };
    Ok(SourceMember {
        role: role.to_owned(),
        point,
    })
}

fn members(g: &FlowGraph, args: &[String]) -> eyre::Result<Vec<SourceMember>> {
    args.iter().map(|a| member(g, a)).collect()
}

fn existing(g: &FlowGraph, name: &str) -> eyre::Result<SignalSource> {
    g.source(name)
        .cloned()
        .ok_or_else(|| eyre::eyre!("no source called '{name}' (`patchbay source list`)"))
}

/// Whether `m` is what `arg` calls it: its role, its id, or its name.
fn is_member(g: &FlowGraph, m: &SourceMember, arg: &str) -> bool {
    m.role.eq_ignore_ascii_case(arg)
        || m.point.eq_ignore_ascii_case(arg)
        || g.index_of(&m.point)
            .and_then(|p| g.point(p))
            .is_some_and(|p| !p.name.is_empty() && p.name.eq_ignore_ascii_case(arg))
}

fn render_source(g: &FlowGraph, s: &SignalSource) -> String {
    let mut out = format!("{}  (colour {})\n", s.name, s.color.saturating_add(1));
    for m in &s.members {
        let place = g
            .index_of(&m.point)
            .map_or_else(|| "not in the rig right now".to_owned(), |p| describe(g, p));
        let role = if m.role.is_empty() { "·" } else { &m.role };
        let _ = writeln!(out, "  {role:<8} {}  {place}", m.point);
    }
    out
}

pub async fn source(c: &PatchbayServiceClient, cmd: SourceCmd, json: bool) -> eyre::Result<()> {
    if let SourceCmd::Delete { name } = &cmd {
        ok_or_msg(c.delete_source(name.clone()).await)?;
        if json {
            println!("{}", serde_json::json!({ "deleted": name }));
        } else {
            println!("source '{name}' deleted");
        }
        return Ok(());
    }
    let g = ok_or_msg(c.flow_graph(false).await)?;
    let edited = match cmd {
        SourceCmd::List | SourceCmd::Delete { .. } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&g.sources)?);
            } else if g.sources.is_empty() {
                println!(
                    "(no sources — `patchbay source set \"Acoustic guitar\" \"DI=Evo DI 1\"`)"
                );
            } else {
                g.sources
                    .iter()
                    .for_each(|s| print!("{}", render_source(&g, s)));
            }
            return Ok(());
        }
        SourceCmd::Set {
            name,
            channels,
            color,
        } => SignalSource {
            color: color.map_or_else(
                || {
                    g.source(&name)
                        .map_or_else(|| next_source_color(&g.sources), |s| s.color)
                },
                |c| c.saturating_sub(1),
            ),
            members: members(&g, &channels)?,
            name,
        },
        SourceCmd::Add { name, channels } => {
            let mut s = existing(&g, &name)?;
            s.members.extend(members(&g, &channels)?);
            s
        }
        SourceCmd::Remove { name, channels } => {
            let mut s = existing(&g, &name)?;
            for arg in &channels {
                let before = s.members.len();
                s.members.retain(|m| !is_member(&g, m, arg));
                if s.members.len() == before {
                    eyre::bail!("'{name}' has no channel '{arg}'");
                }
            }
            s
        }
    };
    let saved = ok_or_msg(c.save_source(edited).await)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&saved)?);
    } else {
        print!("{}", render_source(&g, &saved));
    }
    Ok(())
}
