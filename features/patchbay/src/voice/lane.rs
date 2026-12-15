//! One processed source: the IO thread's side ([`IoSide`]) and the worker
//! thread that runs the processing ([`Lane`]), joined by three lock-free
//! single-producer / single-consumer rings.
//!
//! ```text
//!  IO thread                                     worker thread
//!  capture ─▶ [capture ring]   ─┐
//!  echo ref ─▶ [reference ring] ─┴─▶ 10 ms frames ─▶ FrameProcessor ─┐
//!  mix ◀──────────────────────── [output ring] ◀─────────────────────┘
//! ```
//!
//! The IO thread pushes each cycle's samples and pulls the same number
//! back: it never allocates, locks or waits. The output ring starts
//! *primed* with silence, which is the lane's buffering latency: one IO
//! cycle plus one frame (the worker can only run a frame once a whole one
//! has arrived) plus a small margin for the worker's scheduling. When the
//! worker falls behind anyway the IO thread plays silence for what is
//! missing (an underrun, counted) and the worker primes a little more, so
//! one hiccup does not become a run of them. The samples that played as
//! silence are still queued behind it, so once the worker has caught up it
//! drops a frame for every frame of silence played: latency returns to the
//! primed amount instead of growing with every hiccup over a long call.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer, RingBuffer};

/// Most samples one IO cycle may hand over (the HAL's buffer sizes top
/// out at 4096 frames; anything above this is played as silence).
pub const MAX_CYCLE: usize = 8192;

/// How long the worker sleeps when it has nothing to do.
const POLL: Duration = Duration::from_millis(1);

/// Extra priming per underrun, in frames of processing (a fifth of a
/// frame, 2 ms at 10 ms frames), and how many of them at most.
const MARGIN_DIVISOR: usize = 5;
const MAX_MARGINS: u64 = 10;

/// A frame the processor could not process (it passes the input through).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFailed;

/// Turns one frame of capture (and the far end) into one frame of output.
///
/// With echo cancellation the far end is the reference for the same
/// instant. Runs on the worker thread, so it may allocate; it must keep up
/// with real time. It need
/// not be `Send`: [`Lane::spawn_with`] builds it on the worker itself
/// (`DeepFilterNet`'s model holds `Rc`s).
pub trait FrameProcessor {
    /// Samples per frame (10 ms at the mix rate).
    fn frame_len(&self) -> usize;
    /// Samples of delay the processing itself adds (a denoiser's
    /// lookahead), for reporting.
    fn delay(&self) -> usize;
    /// Process one frame. All three slices are [`Self::frame_len`] long;
    /// `reference` is present exactly when the lane was built with one.
    ///
    /// # Errors
    /// [`FrameFailed`]: `out` holds `capture` unprocessed.
    fn process(
        &mut self,
        capture: &[f32],
        reference: Option<&[f32]>,
        out: &mut [f32],
    ) -> Result<(), FrameFailed>;
}

/// Counters shared between the IO thread, the worker and whoever reports.
#[derive(Debug, Default)]
pub struct LaneStats {
    /// Largest IO cycle seen (samples).
    io_frames: AtomicU32,
    /// IO cycles that found the output short (played partly silent).
    underruns: AtomicU64,
    /// Samples played as silence by those cycles.
    silence: AtomicU64,
    /// Processed samples dropped to win that silence back.
    trimmed: AtomicU64,
    /// Samples dropped because a ring was full.
    overruns: AtomicU64,
    /// Frames processed, and the time spent processing them.
    frames: AtomicU64,
    busy_ns: AtomicU64,
    /// Frames the processor failed.
    failures: AtomicU64,
    /// Samples of silence primed ahead of the stream.
    primed: AtomicU64,
    /// The processor's own delay (samples).
    delay: AtomicU32,
}

/// A snapshot of a lane's [`LaneStats`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaneReport {
    /// Input → output delay of the lane, in milliseconds.
    pub latency_ms: f64,
    /// Share of one CPU core the processing takes (0.02 = 2%).
    pub cpu: f64,
    pub underruns: u64,
    pub overruns: u64,
    pub failures: u64,
    /// Seconds of audio processed so far.
    pub audio_s: f64,
}

impl LaneStats {
    fn bump(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    /// Input → output delay in samples: the silence put ahead of the
    /// stream (priming and underruns) less what was dropped from it, plus
    /// the processor's own delay.
    fn latency(&self) -> u64 {
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);
        load(&self.primed)
            .saturating_add(load(&self.silence))
            .saturating_sub(load(&self.trimmed))
            .saturating_sub(load(&self.overruns))
            .saturating_add(u64::from(self.delay.load(Ordering::Relaxed)))
    }

    /// Silence played and not yet won back (samples).
    fn excess(&self) -> u64 {
        self.silence
            .load(Ordering::Relaxed)
            .saturating_sub(self.trimmed.load(Ordering::Relaxed))
    }

    /// The numbers as of now, for a lane at `sample_rate` with
    /// `frame_len`-sample frames.
    #[must_use]
    pub fn report(&self, sample_rate: u32, frame_len: usize) -> LaneReport {
        let processed = self.frames.load(Ordering::Relaxed);
        let busy_s = Duration::from_nanos(self.busy_ns.load(Ordering::Relaxed)).as_secs_f64();
        let rate = f64::from(sample_rate.max(1));
        let frame_s = u32::try_from(frame_len).map_or(0.0, |f| f64::from(f) / rate);
        let audio_s = u64_to_f64(processed) * frame_s;
        LaneReport {
            latency_ms: u64_to_f64(self.latency()) * 1000.0 / rate,
            cpu: if audio_s > 0.0 { busy_s / audio_s } else { 0.0 },
            underruns: self.underruns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            audio_s,
        }
    }
}

/// `u64 → f64` for counters (exact below 2^53, plenty for reporting).
fn u64_to_f64(v: u64) -> f64 {
    u32::try_from(v).map_or_else(
        |_| f64::from(u32::try_from(v >> 32).unwrap_or(u32::MAX)) * 4_294_967_296.0,
        f64::from,
    )
}

/// How much silence the output ring should hold ahead of the IO thread:
/// one IO cycle (`io_frames`), one processing frame, and a margin that
/// grows by a fifth of a frame per underrun seen (capped).
#[must_use]
pub fn priming_target(io_frames: usize, frame_len: usize, underruns: u64) -> usize {
    let margin = (frame_len / MARGIN_DIVISOR).max(1);
    let margins = usize::try_from(underruns.min(MAX_MARGINS).saturating_add(1)).unwrap_or(1);
    io_frames
        .saturating_add(frame_len)
        .saturating_add(margin.saturating_mul(margins))
}

/// The IO thread's end of a lane. Owned by the render state; only the IO
/// thread uses it.
pub struct IoSide {
    capture: Producer<f32>,
    reference: Option<Producer<f32>>,
    output: Consumer<f32>,
    cap: Box<[f32]>,
    refr: Box<[f32]>,
    out: Box<[f32]>,
    stats: Arc<LaneStats>,
}

impl std::fmt::Debug for IoSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoSide")
            .field("reference", &self.reference.is_some())
            .finish_non_exhaustive()
    }
}

/// Push all of `src` (the caller checked there is room).
fn push_all(ring: &mut Producer<f32>, src: &[f32]) {
    if let Ok(chunk) = ring.write_chunk_uninit(src.len()) {
        chunk.fill_from_iter(src.iter().copied());
    }
}

/// Pop up to `dst.len()` samples into `dst`; how many came.
fn pop_into(ring: &mut Consumer<f32>, dst: &mut [f32]) -> usize {
    let n = ring.slots().min(dst.len());
    let Ok(chunk) = ring.read_chunk(n) else {
        return 0;
    };
    let (a, b) = chunk.as_slices();
    for (d, s) in dst.iter_mut().zip(a.iter().chain(b)) {
        *d = *s;
    }
    chunk.commit_all();
    n
}

impl IoSide {
    /// One IO cycle: let `fill` write this cycle's `frames` capture (and
    /// reference) samples, hand them to the worker and return the
    /// `frames` processed samples that are due now — silence where the
    /// worker is behind. Wait-free.
    pub fn cycle(
        &mut self,
        frames: usize,
        fill: impl FnOnce(&mut [f32], Option<&mut [f32]>),
    ) -> &[f32] {
        let n = frames.min(MAX_CYCLE);
        self.stats
            .io_frames
            .fetch_max(u32::try_from(n).unwrap_or(u32::MAX), Ordering::Relaxed);
        let (Some(cap), Some(refr), Some(out)) = (
            self.cap.get_mut(..n),
            self.refr.get_mut(..n),
            self.out.get_mut(..n),
        ) else {
            return &[];
        };
        fill(cap, self.reference.is_some().then_some(&mut *refr));
        // Capture and reference stay in lockstep: push the same count to
        // both, dropping the same tail from both when the worker is stuck.
        let room = self
            .reference
            .as_ref()
            .map_or(usize::MAX, Producer::slots)
            .min(self.capture.slots());
        let take = n.min(room);
        if take < n {
            LaneStats::bump(
                &self.stats.overruns,
                u64::try_from(n.saturating_sub(take)).unwrap_or(0),
            );
        }
        if let (Some(c), Some(r)) = (cap.get(..take), refr.get(..take)) {
            push_all(&mut self.capture, c);
            if let Some(ring) = self.reference.as_mut() {
                push_all(ring, r);
            }
        }
        let got = pop_into(&mut self.output, out);
        if got < n {
            if let Some(rest) = out.get_mut(got..) {
                rest.fill(0.0);
            }
            LaneStats::bump(&self.stats.underruns, 1);
            LaneStats::bump(
                &self.stats.silence,
                u64::try_from(n.saturating_sub(got)).unwrap_or(0),
            );
        }
        out
    }
}

/// The worker's end: rings, the processor and its frame buffers.
struct Worker<P: FrameProcessor> {
    capture: Consumer<f32>,
    reference: Option<Consumer<f32>>,
    output: Producer<f32>,
    processor: P,
    cap: Vec<f32>,
    refr: Vec<f32>,
    out: Vec<f32>,
    /// Samples of silence primed into the output so far.
    primed: usize,
    stats: Arc<LaneStats>,
}

impl<P: FrameProcessor> Worker<P> {
    /// Top the output's head start up to [`priming_target`].
    fn prime(&mut self) {
        let frame = self.processor.frame_len();
        let io = usize::try_from(self.stats.io_frames.load(Ordering::Relaxed)).unwrap_or(0);
        let target = priming_target(io, frame, self.stats.underruns.load(Ordering::Relaxed));
        let missing = target.saturating_sub(self.primed).min(self.output.slots());
        if missing == 0 {
            return;
        }
        if let Ok(chunk) = self.output.write_chunk_uninit(missing) {
            chunk.fill_from_iter(std::iter::repeat(0.0));
        }
        self.primed = self.primed.saturating_add(missing);
        self.stats.primed.store(
            u64::try_from(self.primed).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Process one frame if a whole one (of capture and reference) is
    /// waiting; whether one was.
    fn step(&mut self) -> bool {
        let frame = self.cap.len();
        let ready = self.capture.slots() >= frame
            && self.reference.as_ref().is_none_or(|r| r.slots() >= frame);
        if !ready {
            return false;
        }
        pop_into(&mut self.capture, &mut self.cap);
        let reference = match self.reference.as_mut() {
            Some(ring) => {
                pop_into(ring, &mut self.refr);
                Some(self.refr.as_slice())
            }
            None => None,
        };
        let started = Instant::now();
        if self
            .processor
            .process(&self.cap, reference, &mut self.out)
            .is_err()
        {
            self.out.copy_from_slice(&self.cap);
            LaneStats::bump(&self.stats.failures, 1);
        }
        let took = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        LaneStats::bump(&self.stats.busy_ns, took);
        LaneStats::bump(&self.stats.frames, 1);
        let frame_u64 = u64::try_from(frame).unwrap_or(u64::MAX);
        if self.stats.excess() >= frame_u64 {
            // A frame of silence already played in this one's place.
            LaneStats::bump(&self.stats.trimmed, frame_u64);
        } else if self.output.slots() >= frame {
            push_all(&mut self.output, &self.out);
        } else {
            LaneStats::bump(&self.stats.overruns, frame_u64);
        }
        true
    }

    /// Everything there is to do right now.
    fn turn(&mut self) {
        self.prime();
        while self.step() {}
    }

    fn run(mut self, stop: &AtomicBool) {
        raise_priority();
        while !stop.load(Ordering::Relaxed) {
            self.turn();
            std::thread::park_timeout(POLL);
        }
    }
}

/// The worker does real-time work: ask the scheduler to treat it so.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn raise_priority() {
    // SAFETY: sets the calling thread's own QoS class; no pointers, and
    // the call has no preconditions.
    let _ = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
    };
}

#[cfg(not(target_os = "macos"))]
const fn raise_priority() {}

/// The worker's ends of the rings, before it has a processor.
struct WorkerEnds {
    capture: Consumer<f32>,
    reference: Option<Consumer<f32>>,
    output: Producer<f32>,
}

/// The rings of a lane: the worker's ends, the IO side, shared stats.
fn rings(with_reference: bool, ring_len: usize) -> (WorkerEnds, IoSide, Arc<LaneStats>) {
    let ring_len = ring_len.max(MAX_CYCLE.saturating_mul(2));
    let (cap_tx, cap_rx) = RingBuffer::new(ring_len);
    let (ref_tx, ref_rx) = if with_reference {
        let (tx, rx) = RingBuffer::new(ring_len);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let (out_tx, out_rx) = RingBuffer::new(ring_len);
    let stats = Arc::new(LaneStats::default());
    let ends = WorkerEnds {
        capture: cap_rx,
        reference: ref_rx,
        output: out_tx,
    };
    let io = IoSide {
        capture: cap_tx,
        reference: ref_tx,
        output: out_rx,
        cap: vec![0.0; MAX_CYCLE].into_boxed_slice(),
        refr: vec![0.0; MAX_CYCLE].into_boxed_slice(),
        out: vec![0.0; MAX_CYCLE].into_boxed_slice(),
        stats: Arc::clone(&stats),
    };
    (ends, io, stats)
}

impl<P: FrameProcessor> Worker<P> {
    /// A worker running `processor` on `ends`, its delay recorded.
    fn new(ends: WorkerEnds, processor: P, stats: Arc<LaneStats>) -> Self {
        let frame = processor.frame_len().max(1);
        stats.delay.store(
            u32::try_from(processor.delay()).unwrap_or(u32::MAX),
            Ordering::Relaxed,
        );
        Self {
            capture: ends.capture,
            reference: ends.reference,
            output: ends.output,
            processor,
            cap: vec![0.0; frame],
            refr: vec![0.0; frame],
            out: vec![0.0; frame],
            primed: 0,
            stats,
        }
    }
}

/// Both ends of a lane over `processor`, not running (tests drive it).
#[cfg(test)]
fn wire<P: FrameProcessor>(
    processor: P,
    with_reference: bool,
    ring_len: usize,
) -> (Worker<P>, IoSide, Arc<LaneStats>) {
    let (ends, io, stats) = rings(with_reference, ring_len);
    (Worker::new(ends, processor, Arc::clone(&stats)), io, stats)
}

/// Why a lane did not start.
#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    /// The worker thread could not be created.
    #[error("voice worker thread: {0}")]
    Thread(#[from] std::io::Error),
    /// The processor failed to build (on the worker).
    #[error("{0}")]
    Build(String),
}

/// A running lane's worker; stopped and joined on drop.
pub struct Lane {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    stats: Arc<LaneStats>,
    frame_len: usize,
}

impl std::fmt::Debug for Lane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lane")
            .field("frame_len", &self.frame_len)
            .finish_non_exhaustive()
    }
}

impl Lane {
    /// Start a worker that first builds its processor with `build` — on
    /// the worker thread, so the processor need not be `Send` — then runs
    /// it, with a reference ring when `with_reference` (echo
    /// cancellation). `ring_len` is each ring's capacity in samples (a
    /// second of audio is plenty). Returns once the processor is built,
    /// with what `build` reported about it.
    ///
    /// # Errors
    /// [`SpawnError::Thread`] when no thread could be made,
    /// [`SpawnError::Build`] when `build` failed.
    pub fn spawn_with<P, R, F>(
        build: F,
        with_reference: bool,
        ring_len: usize,
    ) -> Result<(Self, IoSide, R), SpawnError>
    where
        P: FrameProcessor,
        R: Send + 'static,
        F: FnOnce() -> Result<(P, R), String> + Send + 'static,
    {
        let (ends, io, stats) = rings(with_reference, ring_len);
        let stop = Arc::new(AtomicBool::new(false));
        let (built_tx, built_rx) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("patchbay-voice".to_owned())
            .spawn({
                let stop = Arc::clone(&stop);
                let stats = Arc::clone(&stats);
                move || match build() {
                    Ok((processor, report)) => {
                        let frame = processor.frame_len().max(1);
                        let worker = Worker::new(ends, processor, stats);
                        if built_tx.send(Ok((frame, report))).is_ok() {
                            worker.run(&stop);
                        }
                    }
                    Err(e) => {
                        let _ = built_tx.send(Err(e));
                    }
                }
            })?;
        let lane = |frame_len| Self {
            stop: Arc::clone(&stop),
            thread: Some(thread),
            stats,
            frame_len,
        };
        match built_rx.recv() {
            Ok(Ok((frame, report))) => Ok((lane(frame), io, report)),
            Ok(Err(e)) => {
                drop(lane(1)); // joins the finished thread
                Err(SpawnError::Build(e))
            }
            Err(_) => {
                drop(lane(1));
                Err(SpawnError::Build(
                    "the voice worker died while starting".to_owned(),
                ))
            }
        }
    }

    /// [`Self::spawn_with`] for a processor already built (and `Send`).
    ///
    /// # Errors
    /// As [`Self::spawn_with`].
    pub fn spawn<P: FrameProcessor + Send + 'static>(
        processor: P,
        with_reference: bool,
        ring_len: usize,
    ) -> Result<(Self, IoSide), SpawnError> {
        Self::spawn_with(move || Ok((processor, ())), with_reference, ring_len)
            .map(|(lane, io, ())| (lane, io))
    }

    /// The lane's numbers now, at `sample_rate`.
    #[must_use]
    pub fn report(&self, sample_rate: u32) -> LaneReport {
        self.stats.report(sample_rate, self.frame_len)
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Output = capture, or capture − reference with a reference.
    struct Subtract {
        frame: usize,
        delay: usize,
    }

    impl FrameProcessor for Subtract {
        fn frame_len(&self) -> usize {
            self.frame
        }
        fn delay(&self) -> usize {
            self.delay
        }
        fn process(
            &mut self,
            capture: &[f32],
            reference: Option<&[f32]>,
            out: &mut [f32],
        ) -> Result<(), FrameFailed> {
            assert_eq!(capture.len(), self.frame);
            assert_eq!(out.len(), self.frame);
            for (i, o) in out.iter_mut().enumerate() {
                *o = capture[i] - reference.map_or(0.0, |r| r[i]);
            }
            Ok(())
        }
    }

    fn subtract(frame: usize) -> Subtract {
        Subtract { frame, delay: 0 }
    }

    /// Fails every frame.
    struct Broken;

    impl FrameProcessor for Broken {
        fn frame_len(&self) -> usize {
            4
        }
        fn delay(&self) -> usize {
            0
        }
        fn process(
            &mut self,
            _: &[f32],
            _: Option<&[f32]>,
            _: &mut [f32],
        ) -> Result<(), FrameFailed> {
            Err(FrameFailed)
        }
    }

    /// One IO cycle of `n` samples of the ramp starting at `t` (value
    /// `t + i + 1`, so silence is distinguishable), reference = minus it.
    fn cycle(io: &mut IoSide, t: usize, n: usize) -> Vec<f32> {
        io.cycle(n, |cap, refr| {
            for (i, c) in cap.iter_mut().enumerate() {
                *c = (t + i + 1) as f32;
            }
            if let Some(r) = refr {
                for (i, x) in r.iter_mut().enumerate() {
                    *x = -((t + i + 1) as f32);
                }
            }
        })
        .to_vec()
    }

    /// `cycles` cycles of `n`, the worker taking its turn after each (as
    /// it would between real IO cycles); everything the IO side got.
    fn drive<P: FrameProcessor>(
        worker: &mut Worker<P>,
        io: &mut IoSide,
        cycles: usize,
        n: usize,
    ) -> Vec<f32> {
        worker.turn();
        let mut got = Vec::new();
        for c in 0..cycles {
            got.extend(cycle(io, c * n, n));
            worker.turn();
        }
        got
    }

    /// Index of the first non-silent sample, and whether everything from
    /// there steps by `step`.
    fn continuous(got: &[f32], step: f32) -> (usize, bool) {
        let start = got.iter().position(|v| *v != 0.0).unwrap();
        let ok = got[start..]
            .windows(2)
            .all(|w| (w[1] - w[0] - step).abs() < 1e-3);
        (start, ok)
    }

    #[test]
    fn priming_covers_a_cycle_a_frame_and_a_margin() {
        assert_eq!(priming_target(512, 480, 0), 512 + 480 + 96);
        assert_eq!(priming_target(512, 480, 1), 512 + 480 + 2 * 96);
        // The margin stops growing.
        assert_eq!(priming_target(512, 480, 1000), 512 + 480 + 11 * 96);
        // Before the first cycle: a frame and a margin.
        assert_eq!(priming_target(0, 480, 0), 480 + 96);
    }

    #[test]
    fn output_is_the_input_delayed_by_the_reported_latency() {
        let (mut worker, mut io, stats) = wire(
            Subtract {
                frame: 48,
                delay: 7,
            },
            false,
            0,
        );
        let got = drive(&mut worker, &mut io, 200, 64);
        let (start, ok) = continuous(&got, 1.0);
        assert!(ok, "gap in the stream");
        assert_eq!(got[start], 1.0, "the stream starts at its first sample");
        let r = stats.report(4800, 48);
        // The first cycle finds only the pre-start priming (a frame and a
        // margin), short of a cycle: one underrun, then the worker primes
        // for the real cycle size and it never happens again.
        assert_eq!(r.underruns, 1);
        assert_eq!(r.overruns, 0);
        // The output lags the input by everything played ahead of it: the
        // priming plus the first cycle's shortfall (the pre-start priming
        // covered only a frame and a margin of it).
        let shortfall = 64 - priming_target(0, 48, 0);
        let lag = priming_target(64, 48, 1) + shortfall;
        assert_eq!(start, lag);
        // The shortfall is under a frame, so nothing is trimmed, and the
        // reported latency is the measured lag plus the processor's delay.
        assert!((r.latency_ms - (lag + 7) as f64 * 1000.0 / 4800.0).abs() < 1e-9);
    }

    #[test]
    fn steady_state_never_underruns_for_any_cycle_size() {
        for n in [16, 47, 48, 49, 64, 256, 480, 512, 1024, 4096] {
            let (mut worker, mut io, stats) = wire(subtract(480), false, 0);
            // Learn the cycle size, then reset the count.
            let _ = drive(&mut worker, &mut io, 2, n);
            let before = stats.underruns.load(Ordering::Relaxed);
            let got = drive(&mut worker, &mut io, 300, n);
            assert_eq!(stats.underruns.load(Ordering::Relaxed), before, "cycle {n}");
            assert!(got.iter().any(|v| *v != 0.0));
        }
    }

    #[test]
    fn reference_stays_in_lockstep_with_capture() {
        let (mut worker, mut io, stats) = wire(subtract(48), true, 0);
        let got = drive(&mut worker, &mut io, 100, 64);
        // capture − reference = 2·ramp: only if every frame paired the
        // same instants.
        let (_, ok) = continuous(&got, 2.0);
        assert!(ok);
        assert_eq!(stats.report(4800, 48).overruns, 0);
    }

    #[test]
    fn a_late_worker_means_silence_then_the_stream_resumes() {
        let (mut worker, mut io, stats) = wire(subtract(48), false, 0);
        let mut got = drive(&mut worker, &mut io, 20, 64);
        // Three cycles with the worker not getting a turn.
        for c in 20..23 {
            got.extend(cycle(&mut io, c * 64, 64));
        }
        worker.turn();
        for c in 23..60 {
            got.extend(cycle(&mut io, c * 64, 64));
            worker.turn();
        }
        assert!(stats.underruns.load(Ordering::Relaxed) >= 2);
        // Never stale or repeated samples: whatever plays is silence or
        // the ramp, in order.
        let ramp: Vec<f32> = got.iter().copied().filter(|v| *v != 0.0).collect();
        assert!(ramp.windows(2).all(|w| w[1] > w[0]));
        // The silence was won back by dropping frames, so the latency is
        // within a frame of the priming instead of growing by the stall.
        assert!(stats.trimmed.load(Ordering::Relaxed) > 0);
        assert!(stats.excess() < 48);
        let primed = stats.primed.load(Ordering::Relaxed);
        assert!(
            stats.latency() < primed + 48,
            "{} vs {primed}",
            stats.latency()
        );
    }

    #[test]
    fn a_full_ring_drops_input_and_counts_it() {
        let (mut worker, mut io, stats) = wire(subtract(48), true, 0);
        // The worker never runs: the capture ring fills, and capture and
        // reference drop the same samples.
        for c in 0..(4 * MAX_CYCLE / 512) {
            let _ = cycle(&mut io, c * 512, 512);
        }
        assert!(stats.overruns.load(Ordering::Relaxed) > 0);
        assert_eq!(
            worker.capture.slots(),
            worker.reference.as_ref().unwrap().slots()
        );
        worker.turn();
    }

    #[test]
    fn a_failing_processor_passes_the_input_through() {
        let (mut worker, mut io, stats) = wire(Broken, false, 0);
        let got = drive(&mut worker, &mut io, 40, 16);
        let (_, ok) = continuous(&got, 1.0);
        assert!(ok);
        assert!(stats.failures.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn oversized_cycles_are_capped() {
        let (_worker, mut io, _) = wire(subtract(48), false, 0);
        let out = io.cycle(MAX_CYCLE + 100, |cap, refr| {
            assert_eq!(cap.len(), MAX_CYCLE);
            assert!(refr.is_none());
        });
        assert_eq!(out.len(), MAX_CYCLE);
    }

    #[test]
    fn a_spawned_lane_processes_and_stops_on_drop() {
        let (lane, mut io) = Lane::spawn(subtract(48), true, 0).unwrap();
        let mut heard = false;
        for c in 0..400 {
            heard |= cycle(&mut io, c * 64, 64).iter().any(|v| *v != 0.0);
            std::thread::sleep(Duration::from_millis(1));
            if heard {
                break;
            }
        }
        assert!(heard, "the worker thread never produced output");
        drop(io);
        drop(lane); // joins; would hang if the worker ignored `stop`
    }

    #[test]
    fn a_processor_that_fails_to_build_fails_the_spawn() {
        let err = Lane::spawn_with(|| Err::<(Subtract, ()), _>("no model".to_owned()), false, 0)
            .unwrap_err();
        assert_eq!(err.to_string(), "no model");
        let (_lane, _io, report) =
            Lane::spawn_with(|| Ok((subtract(48), "built")), false, 0).unwrap();
        assert_eq!(report, "built");
    }

    #[test]
    fn cpu_and_latency_report() {
        let stats = LaneStats::default();
        stats.frames.store(100, Ordering::Relaxed); // 1 s of 10 ms frames
        stats.busy_ns.store(20_000_000, Ordering::Relaxed); // 20 ms
        stats.primed.store(400, Ordering::Relaxed);
        stats.silence.store(100, Ordering::Relaxed);
        stats.trimmed.store(48, Ordering::Relaxed);
        stats.delay.store(28, Ordering::Relaxed);
        let r = stats.report(48_000, 480);
        assert!((r.cpu - 0.02).abs() < 1e-9);
        assert!((r.latency_ms - 10.0).abs() < 1e-9);
        assert!((u64_to_f64(1 << 40) - 1_099_511_627_776.0).abs() < 1.0);
    }
}
