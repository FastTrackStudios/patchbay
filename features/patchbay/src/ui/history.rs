//! The History panel: the engine's change journal, newest first, with
//! one-click undo of the newest change still in effect.
//!
//! Reads `history` when the panel mounts and after every undo; there is
//! no live feed, so a change made elsewhere shows on the next refresh.

use dioxus::prelude::*;

use crate::proto::{JournalEntry, UndoRequest, UndoTarget};
use crate::ui::state::{self, PatchbayHandle};

/// Entries shown.
const SHOWN: u32 = 12;

/// The newest entries, or `None` (logged) when the engine can't say.
async fn load(handle: PatchbayHandle) -> Option<Vec<JournalEntry>> {
    handle
        .0
        .history(SHOWN)
        .await
        .map_err(|e| tracing::warn!("history failed: {e:?}"))
        .ok()
}

fn show(mut entries: Signal<Vec<JournalEntry>>, list: Option<Vec<JournalEntry>>) {
    if let Some(list) = list {
        entries.set(list);
    }
}

/// What an undo did, in one line.
fn undo_note(result: Result<crate::proto::ChangeOutcome, String>) -> String {
    match result {
        Err(e) => format!("undo failed: {e}"),
        Ok(o) if o.plan.is_blocked() => {
            let why: Vec<String> = o
                .plan
                .with(crate::proto::StepStatus::Blocked)
                .map(crate::proto::step_line)
                .collect();
            format!("undo refused, nothing changed: {}", why.join("; "))
        }
        Ok(o) if !o.failed.is_empty() => format!("undo stopped part-way: {}", o.failed.join("; ")),
        Ok(o) => format!("undone as #{}", o.entry),
    }
}

#[component]
pub(crate) fn HistoryPanel() -> Element {
    let handle = state::use_patchbay();
    let entries = use_signal(Vec::<JournalEntry>::new);
    let mut note = use_signal(String::new);
    use_future({
        let handle = handle.clone();
        move || {
            let handle = handle.clone();
            async move { show(entries, load(handle).await) }
        }
    });
    let refresh = {
        let handle = handle.clone();
        move |_| {
            let handle = handle.clone();
            spawn(async move { show(entries, load(handle).await) });
        }
    };
    let undo = {
        move |_| {
            let handle = handle.clone();
            spawn(async move {
                let result = handle
                    .0
                    .undo(UndoRequest {
                        target: UndoTarget::Last(1),
                        origin: "app".to_owned(),
                        allow_disruptive: false,
                        dry_run: false,
                    })
                    .await
                    .map_err(|e| format!("{e:?}"));
                note.set(undo_note(result));
                show(entries, load(handle).await);
            });
        }
    };
    let list = entries.read().clone();
    let can_undo = list.iter().any(|e| e.undone_by == 0 && e.undoes.is_empty());
    rsx! {
        div { class: "panel-section",
            h3 { "History" }
            div { class: "preset-save",
                button { class: "chip", onclick: refresh, "refresh" }
                button { class: "chip", disabled: !can_undo,
                    title: "revert the newest change still in effect",
                    onclick: undo, "undo" }
            }
            if !note.read().is_empty() {
                div { class: "apply-report", "{note}" }
            }
            if list.is_empty() {
                div { class: "apply-report", "no changes journaled yet" }
            }
            for e in list {
                {
                    let tip = e.changes.join("\n");
                    let style = if e.undone_by == 0 {
                        ""
                    } else {
                        "opacity:0.5;text-decoration:line-through;"
                    };
                    rsx! {
                        div { class: "preset-row", key: "{e.id}", title: "{tip}",
                            span { class: "preset-name", style: "{style}", "#{e.id} {e.summary}" }
                            span { class: "chip", "{e.origin}" }
                        }
                    }
                }
            }
        }
    }
}
