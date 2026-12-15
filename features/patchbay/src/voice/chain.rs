//! The DSP a processed source runs on its worker, one 10 ms mono frame at
//! a time:
//!
//! ```text
//!  mic ─▶ high-pass + AEC3 ─▶ DeepFilterNet 3 ─▶ AGC2 ─▶ mix
//!         (+ WebRTC NS)        (or nothing)
//!            ▲
//!  reference ┘  (what the Mac plays: the far end of the echo)
//! ```
//!
//! - **Echo cancellation**: WebRTC's AEC3 (what Chrome and Meet run),
//!   through `sonora`, a pure-Rust port of WebRTC's audio processing
//!   module (BSD-3-Clause). It finds the echo delay itself; the reference
//!   comes from the same aggregate device as the mic, so the two never
//!   drift apart.
//! - **Denoise**: `DeepFilterNet` 3 (`deep_filter`, MIT/Apache-2.0, model
//!   weights included under the same terms) — a small neural net, run by
//!   `tract` on the CPU, 48 kHz only, with ~30 ms of lookahead. Or
//!   WebRTC's statistical noise suppressor in the same `sonora` pass: no
//!   added latency, any rate, less thorough on non-stationary noise.
//! - **Auto gain**: WebRTC's AGC2 adaptive digital gain and limiter.
//!
//! Denoising has to follow echo cancellation: AEC3 models the echo path
//! as linear, and a denoiser in front of it would bend that path.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::Array2;
use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, MaxProcessingRate,
    NoiseSuppression, NoiseSuppressionLevel, Pipeline,
};
use sonora::{AudioProcessing, Config, StreamConfig};

use super::{FrameFailed, FrameProcessor};
use crate::host::{Denoise, VoiceSpec};

/// The only rate `DeepFilterNet` 3 runs at.
const DEEPFILTER_RATE: u32 = 48_000;

/// Why a chain could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChainError {
    /// WebRTC processes 10 ms frames: the rate must be a whole number of
    /// samples per 10 ms, within what it supports.
    #[error(
        "voice processing needs a rate that is a multiple of 100 Hz from 8 to 192 kHz; this mix runs at {0} Hz"
    )]
    Rate(u32),
    /// The bundled `DeepFilterNet` model did not load.
    #[error("DeepFilterNet did not load: {0}")]
    DeepFilter(String),
}

/// `DeepFilterNet` with its frame buffers (`[channels, samples]`).
struct DeepFilter {
    model: DfTract,
    input: Array2<f32>,
    output: Array2<f32>,
}

impl DeepFilter {
    fn load(frame: usize) -> Result<Self, ChainError> {
        let model = DfTract::new(DfParams::default(), &RuntimeParams::default_with_ch(1))
            .map_err(|e| ChainError::DeepFilter(e.to_string()))?;
        if model.hop_size != frame {
            return Err(ChainError::DeepFilter(format!(
                "model hop {} ≠ frame {frame}",
                model.hop_size
            )));
        }
        Ok(Self {
            model,
            input: Array2::zeros((1, frame)),
            output: Array2::zeros((1, frame)),
        })
    }

    /// Samples between a sample going in and coming out: the overlap of
    /// its STFT window plus its lookahead frames.
    const fn delay(&self) -> usize {
        let m = &self.model;
        m.fft_size
            .saturating_sub(m.hop_size)
            .saturating_add(m.lookahead.saturating_mul(m.hop_size))
    }

    /// Denoise `buf` in place.
    fn run(&mut self, buf: &mut [f32]) -> Result<(), FrameFailed> {
        copy(self.input.as_slice_mut().ok_or(FrameFailed)?, buf);
        self.model
            .process(self.input.view(), self.output.view_mut())
            .map_err(|_| FrameFailed)?;
        copy(buf, self.output.as_slice().ok_or(FrameFailed)?);
        Ok(())
    }
}

/// `dst ← src` over their common length (they are both one frame).
fn copy(dst: &mut [f32], src: &[f32]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = *s;
    }
}

/// A mono `sonora` pass at `rate` with `config`.
fn apm(rate: u32, config: Config) -> AudioProcessing {
    let mono = StreamConfig::new(rate, 1);
    AudioProcessing::builder()
        .config(Config {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                multi_channel_render: false,
                multi_channel_capture: false,
                ..Pipeline::default()
            },
            ..config
        })
        .capture_config(mono)
        .render_config(mono)
        .build()
}

/// The stages a spec asks for at a rate: what actually runs, and notes
/// on anything that runs differently from what was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stages {
    echo: bool,
    denoise: Denoise,
    auto_gain: bool,
    notes: Vec<String>,
}

/// Decide the stages. `has_reference`: the echo reference is there.
fn stages(spec: &VoiceSpec, rate: u32, has_reference: bool) -> Stages {
    let mut notes = Vec::new();
    let echo = spec.echo.is_some() && has_reference;
    if spec.echo.is_some() && !has_reference {
        notes.push("echo reference not available: echo cancellation off".to_owned());
    }
    let denoise = match spec.denoise {
        Denoise::DeepFilter if rate != DEEPFILTER_RATE => {
            notes.push(format!(
                "DeepFilterNet runs at 48 kHz only (mix: {rate} Hz): using WebRTC's denoiser"
            ));
            Denoise::WebRtc
        }
        d => d,
    };
    Stages {
        echo,
        denoise,
        auto_gain: spec.auto_gain,
        notes,
    }
}

/// Time spent in each stage so far (nanoseconds), shared with whoever
/// reports on the chain.
#[derive(Debug, Default)]
pub struct StageTimes {
    front: AtomicU64,
    deepfilter: AtomicU64,
    agc: AtomicU64,
}

impl StageTimes {
    fn add(counter: &AtomicU64, since: Instant) {
        let ns = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
        counter.fetch_add(ns, Ordering::Relaxed);
    }

    /// Each stage's share of one core over `audio_s` seconds of audio:
    /// `aec 0.5% · deepfilter 1.3% · agc 0.2%` (stages that ran).
    #[must_use]
    pub fn describe(&self, audio_s: f64) -> String {
        if audio_s <= 0.0 {
            return String::new();
        }
        [
            ("aec/ns", &self.front),
            ("deepfilter", &self.deepfilter),
            ("agc", &self.agc),
        ]
        .into_iter()
        .filter_map(|(name, c)| {
            let ns = c.load(Ordering::Relaxed);
            (ns > 0).then(|| {
                let s = std::time::Duration::from_nanos(ns).as_secs_f64();
                format!("{name} {:.1}%", s / audio_s * 100.0)
            })
        })
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

/// A source's voice processing, ready for its worker.
pub struct VoiceChain {
    frame: usize,
    echo: bool,
    /// The denoiser that runs (`DeepFilterNet` may have been swapped out).
    denoise: Denoise,
    /// High-pass, AEC3 and (when it is the denoiser) WebRTC NS.
    front: Option<AudioProcessing>,
    deepfilter: Option<DeepFilter>,
    agc: Option<AudioProcessing>,
    /// The front pass's render output (unused; AEC3 wants somewhere to put it).
    render_out: Vec<f32>,
    /// Ping-pong frame buffers between stages.
    a: Vec<f32>,
    b: Vec<f32>,
    notes: Vec<String>,
    times: Arc<StageTimes>,
}

impl std::fmt::Debug for VoiceChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceChain")
            .field("frame", &self.frame)
            .field("echo", &self.echo)
            .field("front", &self.front.is_some())
            .field("deepfilter", &self.deepfilter.is_some())
            .field("agc", &self.agc.is_some())
            .field("notes", &self.notes)
            .finish_non_exhaustive()
    }
}

impl VoiceChain {
    /// Build the chain `spec` asks for at `sample_rate`; `has_reference`
    /// says whether the echo reference exists (without it, no AEC).
    /// Loading `DeepFilterNet` takes a moment: call it off any UI thread.
    ///
    /// # Errors
    /// [`ChainError::Rate`] for a rate WebRTC can't frame,
    /// [`ChainError::DeepFilter`] if the bundled model fails to load.
    pub fn build(
        spec: &VoiceSpec,
        sample_rate: u32,
        has_reference: bool,
    ) -> Result<Self, ChainError> {
        if !sample_rate.is_multiple_of(100) || !(8_000..=192_000).contains(&sample_rate) {
            return Err(ChainError::Rate(sample_rate));
        }
        let frame =
            usize::try_from(sample_rate / 100).map_err(|_| ChainError::Rate(sample_rate))?;
        let st = stages(spec, sample_rate, has_reference);
        let webrtc_ns = st.denoise == Denoise::WebRtc;
        let front = (st.echo || webrtc_ns).then(|| {
            apm(
                sample_rate,
                Config {
                    high_pass_filter: Some(HighPassFilter::default()),
                    echo_canceller: st.echo.then(EchoCanceller::default),
                    noise_suppression: webrtc_ns.then(|| NoiseSuppression {
                        level: NoiseSuppressionLevel::High,
                        ..NoiseSuppression::default()
                    }),
                    ..Config::default()
                },
            )
        });
        let deepfilter = if st.denoise == Denoise::DeepFilter {
            Some(DeepFilter::load(frame)?)
        } else {
            None
        };
        let agc = st.auto_gain.then(|| {
            apm(
                sample_rate,
                Config {
                    gain_controller2: Some(GainController2 {
                        adaptive_digital: Some(AdaptiveDigital::default()),
                        ..GainController2::default()
                    }),
                    ..Config::default()
                },
            )
        });
        Ok(Self {
            frame,
            echo: st.echo,
            denoise: st.denoise,
            front,
            deepfilter,
            agc,
            render_out: vec![0.0; frame],
            a: vec![0.0; frame],
            b: vec![0.0; frame],
            notes: st.notes,
            times: Arc::default(),
        })
    }

    /// Whether echo cancellation runs (it needs the reference).
    #[must_use]
    pub const fn cancels_echo(&self) -> bool {
        self.echo
    }

    /// Where the time goes, per stage (live).
    #[must_use]
    pub fn stage_times(&self) -> Arc<StageTimes> {
        Arc::clone(&self.times)
    }

    /// The denoiser that runs.
    #[must_use]
    pub const fn denoise(&self) -> Denoise {
        self.denoise
    }

    /// Where the chain runs differently from what was asked, and why.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Run `self.a` through `pass` into `self.b`, then swap them.
    fn pass(
        pass: &mut AudioProcessing,
        a: &mut Vec<f32>,
        b: &mut Vec<f32>,
    ) -> Result<(), FrameFailed> {
        pass.process_capture_f32(&[a.as_slice()], &mut [b.as_mut_slice()])
            .map_err(|_| FrameFailed)?;
        std::mem::swap(a, b);
        Ok(())
    }
}

impl FrameProcessor for VoiceChain {
    fn frame_len(&self) -> usize {
        self.frame
    }

    fn delay(&self) -> usize {
        self.deepfilter.as_ref().map_or(0, DeepFilter::delay)
    }

    fn process(
        &mut self,
        capture: &[f32],
        reference: Option<&[f32]>,
        out: &mut [f32],
    ) -> Result<(), FrameFailed> {
        copy(&mut self.a, capture);
        if let Some(front) = self.front.as_mut() {
            let t = Instant::now();
            if let Some(r) = reference.filter(|_| self.echo) {
                front
                    .process_render_f32(&[r], &mut [self.render_out.as_mut_slice()])
                    .map_err(|_| FrameFailed)?;
            }
            Self::pass(front, &mut self.a, &mut self.b)?;
            StageTimes::add(&self.times.front, t);
        }
        if let Some(df) = self.deepfilter.as_mut() {
            let t = Instant::now();
            df.run(&mut self.a)?;
            StageTimes::add(&self.times.deepfilter, t);
        }
        if let Some(agc) = self.agc.as_mut() {
            let t = Instant::now();
            Self::pass(agc, &mut self.a, &mut self.b)?;
            StageTimes::add(&self.times.agc, t);
        }
        copy(out, &self.a);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::EchoReference;

    fn voice(denoise: Denoise) -> VoiceSpec {
        VoiceSpec {
            echo: Some(EchoReference::SystemAudio),
            denoise,
            auto_gain: false,
        }
    }

    /// Deterministic noise in [-1, 1].
    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 40) as f32 / (1_u64 << 23) as f32) - 1.0
        }
    }

    fn energy(x: &[f32]) -> f64 {
        x.iter().map(|v| f64::from(*v).powi(2)).sum()
    }

    #[test]
    fn stages_follow_the_rate_and_the_reference() {
        let s = stages(&voice(Denoise::DeepFilter), 48_000, true);
        assert!(s.echo);
        assert_eq!(s.denoise, Denoise::DeepFilter);
        assert!(s.notes.is_empty());
        let s = stages(&voice(Denoise::DeepFilter), 44_100, false);
        assert!(!s.echo);
        assert_eq!(s.denoise, Denoise::WebRtc);
        assert_eq!(s.notes.len(), 2);
    }

    #[test]
    fn stage_times_describe_shares_of_a_core() {
        let t = StageTimes::default();
        assert_eq!(t.describe(0.0), "");
        t.front.store(5_000_000, Ordering::Relaxed);
        t.deepfilter.store(13_000_000, Ordering::Relaxed);
        assert_eq!(t.describe(1.0), "aec/ns 0.5% · deepfilter 1.3%");
    }

    #[test]
    fn rejects_rates_webrtc_cannot_frame() {
        assert_eq!(
            VoiceChain::build(&voice(Denoise::Off), 22_050, true).unwrap_err(),
            ChainError::Rate(22_050)
        );
        assert!(VoiceChain::build(&voice(Denoise::Off), 44_100, true).is_ok());
    }

    /// Speakers playing noise, the mic hearing it 30 ms later at half
    /// level: after AEC3 has converged the echo is mostly gone.
    #[test]
    fn cancels_a_delayed_echo() {
        let mut chain = VoiceChain::build(&voice(Denoise::Off), 48_000, true).unwrap();
        assert!(chain.cancels_echo());
        let n = chain.frame_len();
        let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
        let frames = 800; // 8 s
        let far: Vec<f32> = (0..frames * n).map(|_| noise.next() * 0.3).collect();
        let delay = 1440;
        let mut out = vec![0.0; n];
        let (mut e_in, mut e_out) = (0.0, 0.0);
        for f in 0..frames {
            let r = &far[f * n..(f + 1) * n];
            let mic: Vec<f32> = (f * n..(f + 1) * n)
                .map(|i| {
                    if i >= delay {
                        far[i - delay] * 0.5
                    } else {
                        0.0
                    }
                })
                .collect();
            chain.process(&mic, Some(r), &mut out).unwrap();
            if f >= frames / 2 {
                e_in += energy(&mic);
                e_out += energy(&out);
            }
        }
        let erle = 10.0 * (e_in / e_out.max(1e-12)).log10();
        assert!(erle > 20.0, "echo only reduced by {erle:.1} dB");
    }

    /// The `DeepFilterNet` chain loads its bundled model, keeps the frame
    /// size, and says how much delay it adds.
    #[test]
    fn deepfilter_loads_and_reports_its_delay() {
        let mut chain = VoiceChain::build(&voice(Denoise::DeepFilter), 48_000, true).unwrap();
        assert_eq!(chain.frame_len(), 480);
        // 20 ms window, 10 ms hop, two frames of lookahead: 30 ms.
        assert_eq!(chain.delay(), 1440);
        let silence = vec![0.0; 480];
        let mut out = vec![1.0; 480];
        chain.process(&silence, Some(&silence), &mut out).unwrap();
        assert!(out.iter().all(|v| v.abs() < 1e-3));
    }
}
