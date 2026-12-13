//! Mixes: Loopback / OBS-style audio mixes on the host.
//!
//! A mix sums **sources** (an app's audio, an input device's channels,
//! everything the system plays) through channel maps and gains into its
//! **outputs** (output devices — e.g. the "Broadcast" virtual device an
//! app like Discord or `FaceTime` picks as its microphone, or spare
//! playback channels of an interface that loop back into a DAW).
//!
//! The mix itself has `channels` channels (2 = stereo): a source map is
//! `source channel → mix channel`, an output map `mix channel → output
//! channel`, both written `src:dst,src:dst` (0-based).

use facet::Facet;
use serde::{Deserialize, Serialize};

/// Default map: stereo straight through.
#[must_use]
pub fn default_map() -> String {
    "0:0,1:1".to_owned()
}

const fn default_channels() -> u32 {
    2
}

/// Where a mix source takes audio from.
pub mod source_kind {
    /// An application's output (process tap). `target` = bundle id.
    pub const APP: &str = "app";
    /// An input device's capture channels. `target` = device uid.
    pub const INPUT: &str = "input";
    /// Everything the system plays except Patchbay itself.
    pub const SYSTEM: &str = "system";
}

/// One source of a mix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MixSourceConfig {
    /// `app`, `input` or `system` (see [`source_kind`]).
    pub kind: String,
    /// Bundle id (`app`), device uid (`input`), empty (`system`).
    #[serde(default)]
    #[facet(default)]
    pub target: String,
    /// `app` only: take what the app plays to THIS output device (uid),
    /// every channel unmixed — e.g. REAPER's outputs 33–34 on a 64-channel
    /// interface, picked by `map`. Empty = the app's stereo mixdown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[facet(default, skip_serializing_if = String::is_empty)]
    pub device: String,
    /// `source channel → mix channel`, `src:dst,…` (0-based).
    #[serde(default = "default_map")]
    #[facet(default = default_map())]
    pub map: String,
    /// Gain in dB (0 = unity).
    #[serde(default)]
    #[facet(default)]
    pub gain_db: f64,
    /// Muted sources stay configured but pass nothing.
    #[serde(default)]
    #[facet(default)]
    pub muted: bool,
    /// Take this app's audio *away* from where it was playing instead of
    /// copying it: while the mix runs, the app is silent on its own
    /// output device and heard only through this mix.
    ///
    /// `app` sources only — the way to route one app somewhere else on a
    /// system with no per-app output setting. Off by default: Patchbay
    /// never silences an app unless asked.
    #[serde(default)]
    #[facet(default)]
    pub exclusive: bool,
    /// `input` only: clean a microphone up before it is summed (echo
    /// cancellation against what the Mac plays, denoise, auto gain).
    /// Unset = the source passes through untouched, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[facet(default, skip_serializing_if = Option::is_none)]
    pub processing: Option<VoiceProcessing>,
}

/// Which denoiser a processed source runs (see [`VoiceProcessing`]).
pub mod denoise_kind {
    /// No denoising.
    pub const OFF: &str = "off";
    /// `DeepFilterNet` 3: the cleanest, ~30 ms more latency, 48 kHz mixes.
    pub const DEEPFILTER: &str = "deepfilter";
    /// WebRTC's noise suppressor: lighter, no added latency, any rate.
    pub const WEBRTC: &str = "webrtc";
}

fn yes() -> bool {
    true
}

fn default_denoise() -> String {
    denoise_kind::DEEPFILTER.to_owned()
}

/// Realtime voice processing of one `input` source, in this order:
/// echo cancellation (WebRTC AEC3) → denoise → auto gain (WebRTC AGC2).
///
/// For a microphone in a room with speakers: what the Mac plays leaks
/// back into the mic, and a call app with its own echo/noise filters
/// turned off (so music passes cleanly) would send it on. The voice is
/// processed as mono — the average of the source channels its map uses —
/// and the result feeds every mix channel the map sends those channels to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct VoiceProcessing {
    /// Cancel what the Mac plays from the mic signal.
    #[serde(default = "yes")]
    #[facet(default = yes())]
    pub echo_cancel: bool,
    /// What the echo is: empty = everything the system plays except
    /// Patchbay itself; or an app's bundle id (only its audio).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[facet(default, skip_serializing_if = String::is_empty)]
    pub echo_reference: String,
    /// `deepfilter`, `webrtc` or `off` (see [`denoise_kind`]).
    #[serde(default = "default_denoise")]
    #[facet(default = default_denoise())]
    pub denoise: String,
    /// Bring the voice to a steady level.
    #[serde(default = "yes")]
    #[facet(default = yes())]
    pub auto_gain: bool,
}

impl Default for VoiceProcessing {
    /// The `voice` preset: echo cancellation against the system,
    /// `DeepFilterNet`, auto gain.
    fn default() -> Self {
        Self {
            echo_cancel: true,
            echo_reference: String::new(),
            denoise: default_denoise(),
            auto_gain: true,
        }
    }
}

impl VoiceProcessing {
    /// The `voice-light` preset: as [`Default`], with WebRTC's lighter
    /// denoiser (no added latency, any sample rate).
    #[must_use]
    pub fn light() -> Self {
        Self {
            denoise: denoise_kind::WEBRTC.to_owned(),
            ..Self::default()
        }
    }

    /// Short human summary: `echo-cancel + deepfilter + auto-gain`.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.echo_cancel {
            parts.push(if self.echo_reference.is_empty() {
                "echo-cancel".to_owned()
            } else {
                format!("echo-cancel ({})", self.echo_reference)
            });
        }
        if self.denoise != denoise_kind::OFF && !self.denoise.is_empty() {
            parts.push(self.denoise.clone());
        }
        if self.auto_gain {
            parts.push("auto-gain".to_owned());
        }
        if parts.is_empty() {
            "nothing".to_owned()
        } else {
            parts.join(" + ")
        }
    }
}

impl MixSourceConfig {
    /// A source of `kind` with a stereo map, unity gain, unmuted — the
    /// defaults every caller was spelling out.
    #[must_use]
    pub fn new(kind: &str, target: impl Into<String>) -> Self {
        Self {
            kind: kind.to_owned(),
            target: target.into(),
            device: String::new(),
            map: default_map(),
            gain_db: 0.0,
            muted: false,
            exclusive: false,
            processing: None,
        }
    }

    /// An app's stereo mixdown.
    #[must_use]
    pub fn app(bundle_id: impl Into<String>) -> Self {
        Self::new(source_kind::APP, bundle_id)
    }

    /// What an app plays to one output device, every channel unmixed.
    #[must_use]
    pub fn app_on_device(bundle_id: impl Into<String>, device_uid: impl Into<String>) -> Self {
        Self {
            device: device_uid.into(),
            ..Self::app(bundle_id)
        }
    }

    /// An input device's capture channels.
    #[must_use]
    pub fn input(device_uid: impl Into<String>) -> Self {
        Self::new(source_kind::INPUT, device_uid)
    }

    /// Everything the system plays.
    #[must_use]
    pub fn system() -> Self {
        Self::new(source_kind::SYSTEM, String::new())
    }

    /// Whether this is an app tap — the only kind `exclusive` applies to.
    #[must_use]
    pub fn is_app(&self) -> bool {
        self.kind == source_kind::APP
    }

    /// Whether this is an input device — the only kind `processing`
    /// applies to.
    #[must_use]
    pub fn is_input(&self) -> bool {
        self.kind == source_kind::INPUT
    }
}

/// One output of a mix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MixOutputConfig {
    /// Output device uid (`Broadcast_UID`, `com.antelope.…`).
    pub device: String,
    /// `mix channel → output channel`, `src:dst,…` (0-based).
    #[serde(default = "default_map")]
    #[facet(default = default_map())]
    pub map: String,
    /// Gain in dB (0 = unity).
    #[serde(default)]
    #[facet(default)]
    pub gain_db: f64,
    /// Muted outputs stay configured but pass nothing.
    #[serde(default)]
    #[facet(default)]
    pub muted: bool,
}

impl MixOutputConfig {
    /// An output to `device_uid` with a stereo map, unity gain, unmuted.
    #[must_use]
    pub fn new(device_uid: impl Into<String>) -> Self {
        Self {
            device: device_uid.into(),
            map: default_map(),
            gain_db: 0.0,
            muted: false,
        }
    }
}

/// A saved mix (config section `mixes`, upsert by `name`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MixConfig {
    /// Unique name.
    pub name: String,
    /// Mix channel count (2 = stereo).
    #[serde(default = "default_channels")]
    #[facet(default = default_channels())]
    pub channels: u32,
    #[serde(default)]
    #[facet(default)]
    pub sources: Vec<MixSourceConfig>,
    #[serde(default)]
    #[facet(default)]
    pub outputs: Vec<MixOutputConfig>,
    /// `false` keeps the mix saved but stopped. Unset = running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[facet(default, skip_serializing_if = Option::is_none)]
    pub enabled: Option<bool>,
}

impl MixConfig {
    /// Whether the mix should run.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// Live state of one source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MixSourceStatus {
    /// Human label (`REAPER`, `Input: Galaxy32`, …).
    pub label: String,
    /// Feeding the mix right now.
    pub active: bool,
    /// Why not (app not running, device missing, …).
    #[serde(default)]
    #[facet(default)]
    pub reason: String,
    /// Channels the source delivers.
    pub channels: u32,
    /// Voice processing as it runs (`echo-cancel + deepfilter + auto-gain
    /// · 53 ms · 2.1% CPU`), or why it could not; empty when the source
    /// isn't processed.
    #[serde(default)]
    #[facet(default)]
    pub processing: String,
}

/// Live state of one output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MixOutputStatus {
    /// Output device display name.
    pub device_name: String,
    /// This output clocks the mix (the first one).
    pub clock: bool,
}

/// A mix: its config and, when running, its live state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MixView {
    pub config: MixConfig,
    /// Rendering now.
    pub running: bool,
    /// Why it isn't (empty when running or disabled).
    #[serde(default)]
    #[facet(default)]
    pub error: String,
    /// Per source, same order as `config.sources` (empty when stopped).
    #[serde(default)]
    #[facet(default)]
    pub sources: Vec<MixSourceStatus>,
    /// Per output, same order as `config.outputs` (empty when stopped).
    #[serde(default)]
    #[facet(default)]
    pub outputs: Vec<MixOutputStatus>,
    /// Diagnostics (running mixes): what each of the mix's input buffers
    /// is, and whether the device's actual layout matched the plan.
    #[serde(default)]
    #[facet(default)]
    pub layout: String,
}

/// Peak levels since the previous call (linear 0..1+).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MixMeters {
    pub name: String,
    /// Per source, per source channel (pre-gain).
    pub sources: Vec<Vec<f32>>,
    /// Per output, per mapped output channel (post-mix).
    pub outputs: Vec<Vec<f32>>,
    /// Diagnostics: every raw input buffer of the mix's device, in the
    /// order `MixView::layout` lists them (all channels, pre-everything).
    #[serde(default)]
    #[facet(default)]
    pub inputs: Vec<f32>,
}

/// An application that can be a mix source.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, Facet)]
pub struct HostApp {
    pub bundle_id: String,
    pub name: String,
    /// Producing audio right now.
    pub playing: bool,
    /// Recording right now.
    #[serde(default)]
    #[facet(default)]
    pub recording: bool,
    /// Every process behind the app (a browser is many). Unstable —
    /// address an app by `bundle_id`, never by a pid.
    #[serde(default)]
    #[facet(default)]
    pub pids: Vec<i32>,
    /// UIDs of the devices it is playing to.
    #[serde(default)]
    #[facet(default)]
    pub output_devices: Vec<String>,
    /// UIDs of the devices it is recording from.
    #[serde(default)]
    #[facet(default)]
    pub input_devices: Vec<String>,
}

/// An audio device that can be a mix source (inputs) or output.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, Facet)]
pub struct HostDevice {
    pub uid: String,
    pub name: String,
    pub input_channels: u32,
    pub output_channels: u32,
    /// `hardware`, `virtual` or `aggregate`.
    #[serde(default)]
    #[facet(default)]
    pub kind: String,
    /// Four-char transport code (`bltn`, `usb `, `virt`, `grup`, …).
    #[serde(default)]
    #[facet(default)]
    pub transport: String,
    /// Nominal rate in Hz, 0 when the device doesn't report one.
    #[serde(default)]
    #[facet(default)]
    pub sample_rate: f64,
    /// `output`, `input`, `both` or `none` — which system default it is.
    #[serde(default)]
    #[facet(default)]
    pub default_role: String,
    /// Some process has it running.
    #[serde(default)]
    #[facet(default)]
    pub in_use: bool,
}

impl HostDevice {
    /// The system plays here by default.
    #[must_use]
    pub fn is_default_output(&self) -> bool {
        matches!(self.default_role.as_str(), "output" | "both")
    }

    /// The system records from here by default.
    #[must_use]
    pub fn is_default_input(&self) -> bool {
        matches!(self.default_role.as_str(), "input" | "both")
    }
}

/// Something about the host that needs the user's attention, with the
/// action that resolves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct HostProblem {
    /// `warn` (degraded) or `error` (that feature cannot work).
    pub severity: String,
    /// One line: what is wrong.
    pub summary: String,
    /// What it means in practice.
    #[serde(default)]
    #[facet(default)]
    pub detail: String,
    /// A stable tag for the fix, so a UI can offer the right button and
    /// an agent can act on it: `request_permissions`, `install_driver`,
    /// `device_offline`, `mix_failed`.
    #[serde(default)]
    #[facet(default)]
    pub fix: String,
}

/// Everything the "Now" dashboard shows, in one read.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, Facet)]
pub struct HostOverview {
    /// Host audio works here (macOS with Core Audio).
    pub supported: bool,
    /// Apps with an audio client, playing first.
    pub apps: Vec<HostApp>,
    pub devices: Vec<HostDevice>,
    pub virtual_devices: VirtualDevicesStatus,
    pub aggregates: Vec<AggregateView>,
    pub mixes: Vec<MixView>,
    pub problems: Vec<HostProblem>,
}

/// One app's peak since the previous read (linear, 0..1+), keyed by
/// bundle id. Only apps the metering probe covers appear.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct AppMeter {
    pub bundle_id: String,
    pub peak: f32,
}

/// What mixes can be built from on this host.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, Facet)]
pub struct HostTargets {
    /// Mixes can run here (macOS with Core Audio).
    pub supported: bool,
    pub apps: Vec<HostApp>,
    pub devices: Vec<HostDevice>,
}

/// A Patchbay virtual audio device (published by `Patchbay.driver`).
///
/// A loopback apps can pick as an output (Patchbay takes the audio) or as
/// an input / microphone (they hear a mix). Created, renamed and removed
/// at runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct VirtualDeviceView {
    /// Core Audio UID (what mixes reference; survives renames).
    pub uid: String,
    pub name: String,
    pub channels: u32,
    #[serde(default)]
    #[facet(default)]
    pub hidden: bool,
}

/// The virtual-device driver and what it publishes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Facet)]
pub struct VirtualDevicesStatus {
    /// `Patchbay.driver` is installed and loaded.
    pub driver_loaded: bool,
    pub devices: Vec<VirtualDeviceView>,
}

/// A public aggregate device Patchbay made (e.g. "REAPER I/O" =
/// Galaxy32 + Patchbay, for a DAW that can only open one device).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct AggregateView {
    pub uid: String,
    pub name: String,
    pub input_channels: u32,
    pub output_channels: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_saved_before_processing_load_unprocessed() {
        let old = r#"{"kind":"input","target":"Insta360_UID","map":"0:0,0:1","gain_db":0.0,"muted":false,"exclusive":false}"#;
        let s: MixSourceConfig = serde_json::from_str(old).unwrap();
        assert_eq!(s.processing, None);
        assert_eq!(
            s,
            MixSourceConfig {
                map: "0:0,0:1".into(),
                ..MixSourceConfig::input("Insta360_UID")
            }
        );
        // And an unprocessed source writes no `processing` key.
        assert!(!serde_json::to_string(&s).unwrap().contains("processing"));
    }

    #[test]
    fn processing_round_trips_and_defaults_to_the_voice_preset() {
        let s = MixSourceConfig {
            processing: Some(VoiceProcessing::default()),
            ..MixSourceConfig::input("Insta360_UID")
        };
        let back: MixSourceConfig =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        let partial: VoiceProcessing = serde_json::from_str("{}").unwrap();
        assert_eq!(partial, VoiceProcessing::default());
        assert!(partial.echo_cancel && partial.auto_gain);
        assert_eq!(partial.denoise, denoise_kind::DEEPFILTER);
    }

    #[test]
    fn summaries() {
        assert_eq!(
            VoiceProcessing::default().summary(),
            "echo-cancel + deepfilter + auto-gain"
        );
        let p = VoiceProcessing {
            echo_reference: "com.google.Chrome".into(),
            denoise: denoise_kind::OFF.into(),
            auto_gain: false,
            ..VoiceProcessing::default()
        };
        assert_eq!(p.summary(), "echo-cancel (com.google.Chrome)");
        let none = VoiceProcessing {
            echo_cancel: false,
            ..p
        };
        assert_eq!(none.summary(), "nothing");
        assert_eq!(VoiceProcessing::light().denoise, denoise_kind::WEBRTC);
    }
}
