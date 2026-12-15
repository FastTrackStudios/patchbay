//! An Apollo as a console: input strips, aux returns and the monitor
//! section, with the names, faders, pans and mutes the engine carries.
//!
//! Everything here is pushed by the engine (UA Console, `ConsoleLink`, the
//! front panel and other clients write to the same engine), so this never
//! polls. Inputs the engine marks inactive (an unlit ADAT bank, the
//! spare virtual channels) are left out. The I/O matrix is the core's
//! generic router.

use dioxus::prelude::*;
use patchbay::proto::DeviceView;
use patchbay::ui::FamilyViews;
use patchbay::ui::kit::{
    ChannelStrip, EmptyState, Leaves, ParamFacts, Params, count_under, strips,
};

/// What the Apollo registers: its console above the generic device view.
#[must_use]
pub fn views() -> FamilyViews {
    FamilyViews {
        console: Some(|view| rsx! { ApolloConsole { view } }),
        ..FamilyViews::new(crate::KIND)
    }
}

/// An Apollo strip: named, no colour or icon, and a mute.
pub const APOLLO_LEAVES: Leaves = Leaves {
    name: "name",
    color: "",
    icon: "",
    level: "level",
    pan: "pan",
    on: "mute",
    on_inverted: true,
};

/// Which bank is showing.
static BANK: GlobalSignal<usize> = Signal::global(|| 0);

/// The strips of `base` (`input`, `aux`) the engine says are active.
fn active(view: &DeviceView, params: &Params<'_>, base: &str) -> Vec<(String, String)> {
    (1..=count_under(view, base))
        .filter(|n| params.toggle(&format!("{base}/{n}/active")).unwrap_or(true))
        .map(|n| {
            let prefix = format!("{base}/{n}");
            let label = params
                .text(&format!("{prefix}/name"))
                .unwrap_or_else(|| format!("{base} {n}"));
            (prefix, label)
        })
        .collect()
}

/// The monitor line: level, mute, dim, mono and the clock.
fn monitor_line(params: &Params<'_>) -> String {
    let Some(db) = params.level("monitor/level") else {
        return String::new();
    };
    let flag = |path: &str, word: &str| {
        if params.toggle(path).unwrap_or(false) {
            format!(" · {word}")
        } else {
            String::new()
        }
    };
    let clock = params
        .choice("clock/source")
        .map(|c| format!(" · clock {c}"))
        .unwrap_or_default();
    format!(
        "monitor {db:.1} dB{}{}{}{clock}",
        flag("monitor/mute", "MUTE"),
        flag("monitor/dim", "DIM"),
        flag("monitor/mono", "MONO"),
    )
}

#[component]
pub fn ApolloConsole(view: DeviceView) -> Element {
    let params = Params::index(&view);
    let banks = [
        ("Inputs", active(&view, &params, "input")),
        ("Aux", active(&view, &params, "aux")),
    ];
    let selected = (*BANK.read()).min(banks.len().saturating_sub(1));
    let monitor = monitor_line(&params);
    let Some((_, prefixes)) = banks.get(selected) else {
        return rsx! {
            EmptyState { title: "Nothing to show yet".to_owned(),
                p { "The engine hasn't reported any channels." }
            }
        };
    };
    let strips = strips(&params, prefixes.clone(), APOLLO_LEAVES);
    let facts = strips
        .first()
        .map(|s| ParamFacts::read(&params, s, APOLLO_LEAVES))
        .unwrap_or_default();
    let facts = use_signal(|| facts);

    rsx! {
        div { class: "console",
            div { class: "console-bar",
                for (i, (label, _)) in banks.iter().enumerate() {
                    button {
                        key: "{label}",
                        class: if i == selected { "chip on" } else { "chip" },
                        onclick: move |_| *BANK.write() = i,
                        "{label}"
                    }
                }
                if !monitor.is_empty() {
                    span { class: "console-scene", "{monitor}" }
                }
            }
            div { class: "dev-strips",
                if strips.is_empty() {
                    p { class: "dim-note", "No active channels in this bank." }
                }
                for s in strips {
                    ChannelStrip {
                        key: "{s.prefix}",
                        strip: s,
                        leaves: APOLLO_LEAVES,
                        params_of: facts,
                    }
                }
            }
            p { class: "dim-note console-note",
                "Faders, pans, mutes and names come straight from the UA Mixer Engine — Console, "
                "ConsoleLink and the front panel write there too, and their changes show up "
                "without a refresh. Preamps, sends, CUE sources and the clock are in the "
                "parameter list below; the I/O matrix is the router."
            }
        }
    }
}
