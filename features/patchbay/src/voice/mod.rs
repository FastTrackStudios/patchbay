//! Realtime voice processing for mix sources: a microphone echo-cancelled
//! against what the Mac plays, denoised and levelled before it is summed.
//!
//! The mix's IO thread only sums and must never wait, so the processing
//! runs on a worker thread per processed source ([`Lane`]), fed and drained
//! through lock-free rings in 10 ms frames ([`lane`]'s docs have the
//! picture). What runs on the worker is a [`FrameProcessor`]; on macOS
//! that is [`VoiceChain`]: WebRTC AEC3 → `DeepFilterNet` 3 (or WebRTC's
//! noise suppressor) → WebRTC AGC2.

mod lane;

#[cfg(target_os = "macos")]
mod chain;

pub use lane::{
    FrameFailed, FrameProcessor, IoSide, Lane, LaneReport, LaneStats, MAX_CYCLE, SpawnError,
    priming_target,
};

#[cfg(target_os = "macos")]
pub use chain::{ChainError, StageTimes, VoiceChain};

/// One line for a lane's status: `53 ms · 2.1% CPU`, plus any dropouts.
#[must_use]
pub fn describe(report: &LaneReport) -> String {
    use std::fmt::Write as _;
    let mut s = format!(
        "{:.0} ms · {:.1}% CPU",
        report.latency_ms,
        report.cpu * 100.0
    );
    if report.underruns > 0 {
        let _ = write!(s, " · {} dropouts", report.underruns);
    }
    if report.failures > 0 {
        let _ = write!(s, " · {} failed frames", report.failures);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_a_lane() {
        let mut r = LaneReport {
            latency_ms: 52.6,
            cpu: 0.0214,
            underruns: 0,
            overruns: 0,
            failures: 0,
            audio_s: 1.0,
        };
        assert_eq!(describe(&r), "53 ms · 2.1% CPU");
        r.underruns = 2;
        r.failures = 1;
        assert_eq!(
            describe(&r),
            "53 ms · 2.1% CPU · 2 dropouts · 1 failed frames"
        );
    }
}
