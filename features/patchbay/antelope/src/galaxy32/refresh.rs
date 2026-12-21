//! How often each part of the Galaxy32 is re-read.
//!
//! The adapter keeps a mirror of the device. Most of it is kept current
//! without asking: our own writes are confirmed and applied, and the
//! Manager Server relays other clients' writes as notifications
//! (`set_mixer`, `set_reverb_config`, `set_stereo_link`,
//! `set_trim_config`, `set_afx_order`, `set_<effect>_conf`,
//! `set_panning_law`), while monitor, clock and gains ride the cyclic
//! state. The re-read is the safety net for what the server doesn't
//! relay, so each [`Section`] has its own cadence:
//!
//! - **Routing**, every [`FAST`]: the panel's routing edits are not
//!   reliably notified, and this is how they are noticed.
//! - **Everything else**, every [`SLOW`], staggered so the slow sections
//!   don't all land on the same tick: they are event-driven, and the
//!   re-read only catches a notification that never came.
//!
//! A section is read sooner when something says the mirror can't be
//! trusted for it: a write to it ([`Schedule::mark_due`]), a notified
//! change the mirror can't place (a new AFX insert's fields), or a lost
//! event (the whole mirror is dropped and read again).
//!
//! Requests per minute, steady state (counted by the tests below):
//! 66 reads every 5 s before (792/min, plus 20/min of slow sections),
//! 228 + 67 = 295/min now. AFX insert configs come on top in both, one
//! read per loaded insert per minute.

use std::time::Duration;

use tokio::time::Instant;

use super::params::ParamPath;

/// The routing cadence.
pub const FAST: Duration = Duration::from_secs(5);
/// The cadence of every event-driven section.
pub const SLOW: Duration = Duration::from_secs(60);

/// One part of the device that is read as a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    /// Every routing page (`get_routing`).
    Routing,
    /// The four mixers' strips (`get_mixer`).
    Mixer,
    /// The four mixers' reverbs (`get_reverb_config`).
    Reverb,
    /// The stereo-link tables (`get_*_links`).
    Links,
    /// Both trim banks (`get_trim_configs`).
    Trims,
    /// Panning law, mic emulations, surround, HDX delays.
    Sections,
    /// Each AFX strip's order (`get_afx_strip_order`) and the loaded
    /// inserts' configs.
    Afx,
}

impl Section {
    /// Every section, in the order a read assembles them.
    pub const ALL: [Self; 7] = [
        Self::Routing,
        Self::Mixer,
        Self::Reverb,
        Self::Links,
        Self::Trims,
        Self::Sections,
        Self::Afx,
    ];

    /// How often the section is re-read when nothing asks sooner.
    #[must_use]
    pub const fn cadence(self) -> Duration {
        match self {
            Self::Routing => FAST,
            Self::Mixer | Self::Reverb | Self::Links | Self::Trims | Self::Sections | Self::Afx => {
                SLOW
            }
        }
    }

    /// Requests one read of the section sends (AFX insert configs not
    /// counted: one per loaded insert, read once per [`Self::Afx`] read).
    #[cfg(test)]
    fn requests(self) -> usize {
        use super::tables::{AFX_STRIPS, LINK_TABLES, MIXERS, OUTPUT_PAGES, SURROUND_CHANNELS};
        match self {
            Self::Routing => OUTPUT_PAGES.len(),
            Self::Mixer | Self::Reverb => usize::from(MIXERS),
            Self::Links => LINK_TABLES.len(),
            Self::Trims => 2,
            // Panning law, mic emulations, one per surround channel, the
            // surround global, HDX delays.
            Self::Sections => usize::from(SURROUND_CHANNELS).saturating_add(4),
            Self::Afx => usize::from(AFX_STRIPS),
        }
    }

    /// The section a param belongs to; `None` for what the cyclic state
    /// carries (monitor, clock, gains), which costs no request.
    #[must_use]
    pub const fn of(p: &ParamPath) -> Option<Self> {
        match p {
            ParamPath::Strip { .. } => Some(Self::Mixer),
            ParamPath::Reverb { .. } => Some(Self::Reverb),
            ParamPath::Link { .. } => Some(Self::Links),
            ParamPath::TrimControl(_) | ParamPath::TrimLevel { .. } => Some(Self::Trims),
            ParamPath::PanningLaw
            | ParamPath::MicEmu { .. }
            | ParamPath::Surround { .. }
            | ParamPath::SurroundEq { .. }
            | ParamPath::SurroundGlobal(_)
            | ParamPath::HdxDelay { .. } => Some(Self::Sections),
            ParamPath::AfxEffect { .. }
            | ParamPath::AfxField { .. }
            | ParamPath::AfxBypass { .. } => Some(Self::Afx),
            ParamPath::MonitorVolume
            | ParamPath::MonitorToggle(_)
            | ParamPath::SyncSource
            | ParamPath::SampleRate
            | ParamPath::MeasuredRate
            | ParamPath::Locked
            | ParamPath::Cyclic(_) => None,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Routing => 0,
            Self::Mixer => 1,
            Self::Reverb => 2,
            Self::Links => 3,
            Self::Trims => 4,
            Self::Sections => 5,
            Self::Afx => 6,
        }
    }
}

/// When each section is next due.
#[derive(Debug, Clone)]
pub struct Schedule {
    next: [Instant; 7],
}

impl Schedule {
    /// Everything due now (the first read is a full one).
    #[must_use]
    pub const fn new(now: Instant) -> Self {
        Self { next: [now; 7] }
    }

    /// The sections due at `now`, in [`Section::ALL`] order.
    #[must_use]
    pub fn due(&self, now: Instant) -> Vec<Section> {
        Section::ALL
            .into_iter()
            .filter(|s| self.next.get(s.index()).is_none_or(|at| *at <= now))
            .collect()
    }

    /// `sections` were read at `now`: each is next due a cadence later.
    /// After a full read the slow sections are spread over the slow
    /// cadence, one [`FAST`] tick apart, so they never all land on one
    /// tick again.
    pub fn read(&mut self, sections: &[Section], now: Instant) {
        let full = Section::ALL.iter().all(|s| sections.contains(s));
        let mut stagger = Duration::ZERO;
        for &s in sections {
            let offset = if full && s.cadence() == SLOW {
                stagger = stagger.saturating_add(FAST);
                stagger.saturating_sub(FAST)
            } else {
                Duration::ZERO
            };
            let after = s.cadence().saturating_add(offset);
            self.set(s, now.checked_add(after).unwrap_or(now));
        }
    }

    /// Read `section` on the next tick.
    pub fn mark_due(&mut self, section: Section, now: Instant) {
        self.set(section, now);
    }

    /// Read everything on the next tick.
    pub const fn mark_all_due(&mut self, now: Instant) {
        self.next = [now; 7];
    }

    fn set(&mut self, s: Section, at: Instant) {
        if let Some(slot) = self.next.get_mut(s.index()) {
            *slot = at;
        }
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    /// Requests a minute of ticks every [`FAST`] sends, from a schedule that
    /// has settled (its first full read is an hour behind).
    fn reads_per_minute(start: Instant) -> usize {
        let mut sched = Schedule::new(start);
        let mut count = 0_usize;
        let ticks = SLOW.as_secs().saturating_mul(61) / FAST.as_secs();
        let mut now = start;
        for tick in 0..ticks {
            let due = sched.due(now);
            // Count only the last minute.
            if tick >= ticks.saturating_sub(SLOW.as_secs() / FAST.as_secs()) {
                count = due
                    .iter()
                    .fold(count, |n, s| n.saturating_add(s.requests()));
            }
            sched.read(&due, now);
            now = now.checked_add(FAST).unwrap_or(now);
        }
        count
    }

    #[test]
    fn the_first_read_is_full_then_only_routing_is_fast() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        assert_eq!(s.due(t0), Section::ALL);
        s.read(&Section::ALL, t0);
        let t1 = t0 + FAST;
        assert_eq!(s.due(t1), [Section::Routing]);
        s.read(&[Section::Routing], t1);
        // The slow sections come one tick apart, starting a minute in.
        let mut seen = Vec::new();
        let mut now = t1;
        for _ in 0..24 {
            now += FAST;
            let due = s.due(now);
            assert!(due.contains(&Section::Routing));
            let slow: Vec<Section> = due.into_iter().filter(|x| *x != Section::Routing).collect();
            assert!(slow.len() <= 1, "slow sections bunched: {slow:?}");
            seen.extend(slow.iter().copied());
            s.read(&[Section::Routing], now);
            s.read(&slow, now);
        }
        for sec in Section::ALL.into_iter().skip(1) {
            assert!(seen.contains(&sec), "{sec:?} never re-read");
        }
    }

    #[test]
    fn a_write_makes_its_section_due_now() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        s.read(&Section::ALL, t0);
        let t1 = t0 + Duration::from_secs(1);
        assert!(s.due(t1).is_empty());
        s.mark_due(Section::Afx, t1);
        assert_eq!(s.due(t1), [Section::Afx]);
    }

    #[test]
    fn requests_per_minute_before_and_after() {
        // Before: everything but the slow sections every 5 s.
        let fast_before: usize = Section::ALL
            .into_iter()
            .filter(|s| *s != Section::Sections)
            .map(Section::requests)
            .sum();
        assert_eq!(fast_before, 66);
        assert_eq!(fast_before * 12 + Section::Sections.requests(), 812);
        // After: routing every 5 s, the rest once a minute.
        assert_eq!(Section::Routing.requests() * 12, 228);
        assert_eq!(reads_per_minute(Instant::now()), 295);
    }

    #[test]
    fn every_param_kind_has_a_section_or_is_free() {
        assert_eq!(Section::of(&ParamPath::Locked), None);
        assert_eq!(Section::of(&ParamPath::PanningLaw), Some(Section::Sections));
    }
}
