# Devices: the adapter layer

patchbay routes PipeWire today. The device layer extends it to the hardware
around it — interfaces, mixers, network audio — so one app can route and
control everything. It has two parts:

```
crates/device              patchbay-device    generic model + DeviceAdapter trait (no vendor code)
features/patchbay/antelope  patchbay-antelope  Antelope Galaxy32 via the Manager Server: a family and an extension of its own
features/patchbay/yamaha-tf  patchbay-yamaha-tf  Yamaha TF over RCP (+ subnet discovery): a family and an extension of its own
features/patchbay/apollo     patchbay-apollo     UA Apollo via the UA Mixer Engine (+ Bonjour): a family and an extension of its own
crates/adapters/dante      patchbay-dante     the Dante network over inferno-net (mDNS + ARC)
crates/adapters/<family>   patchbay-<family>  one crate per hardware family
```

Adapters depend on `patchbay-device`. `patchbay-device` never depends on an
adapter, and `patchbay-proto` depends on neither: the engine converts the
model into Facet wire types (see [In the app](#in-the-app-hub-rpc-cli-ui)).

## The generic model (`patchbay-device`)

| Concept | Type | Notes |
|---|---|---|
| Identity | `DeviceId`, `DeviceInfo` | `vendor:model:serial`, e.g. `antelope:galaxy32:4202524000109`. Build it from the hardware serial, never from an address. Presets persist it. |
| Router | `PortGroup` (inputs, outputs), `ChannelRef{group, channel}` (0-based), `Crosspoint{output, source: Option<ChannelRef>}` | **Router semantics.** Each output channel has at most one source. Antelope routing pages, Dante subscriptions and Yamaha input patching all work this way. A device without a router, such as the TF1 over RCP, has empty groups. |
| Parameters | `Param{path, label, kind, value, writable, disruptive}`, `ParamKind`, `ParamValue` | Slash paths such as `mixer/1/strip/16/level` (1-based, like the panel). Kinds are `Level{min_db,max_db}`, `Pan` (-1..1), `Toggle`, `Enum{options}`, `Int{min,max}` and `Text`. Channel names and colours are `Text` params. |
| Snapshot | `DeviceSnapshot{info, inputs, outputs, routes, params}` | Read from the device. Has lookup helpers. |
| Events | `DeviceEvent` | `ParamChanged`, `RouteChanged`, `Online`, `Offline`, `SnapshotReplaced` (re-read everything). |
| Meters | `DeviceMeters{live, readings}`, `MeterReading{group, channel, label, peak_db, clip}` | Measurements, not params or events: peak dBFS per channel (`-inf` below the floor), the device's clip flag, `has_signal` above -60 dBFS, `is_clipping` at 0 dBFS or flagged. `DeviceAdapter::meters` (default `Unsupported`) is **on demand**: a call keeps the device's meter stream on for a hold, and it stops by itself when nobody asks. |
| Behaviour | `DeviceAdapter` | `info`, `snapshot`, `apply_param(path, value, WriteGuard)` / `set_param`, `set_route`, `subscribe`, `meters`. Uses native `async fn` in traits with `Send` futures. `DynDeviceAdapter` is the object-safe, boxed-future twin (blanket impl) for `Vec<Box<dyn DynDeviceAdapter>>`. |
| Errors | `DeviceError` | Clonable string variants: `Offline`, `Timeout`, `UnknownParam`, `UnknownPort`, `InvalidValue`, `ReadOnly`, `DisruptiveWrite`, `Unsupported`, `Protocol`, `Transport`. |

### Contract every adapter keeps

1. **The device is the source of truth.** Reads come from the device. After a
   write, the adapter reads the value back, or waits for it in the device's
   periodic state, before it reports success. Events carry the confirmed
   value. Hardware panels and other clients write too, and some vendor panels
   cache their state and later overwrite yours, so never trust a local cache
   over a read.
2. **Router semantics.** `set_route(output, source)` replaces the one source
   of that output channel. `None` means silence.
3. **Disruptive writes need an opt-in.** Params that drop audio carry
   `disruptive: true`, for example clock source and sample rate. The adapter
   refuses them with `DisruptiveWrite` unless the caller passes
   `WriteGuard::AllowDisruptive`.
4. **Stable identity.** `DeviceId` and group ids must survive reconnects and
   port changes. Prefer the vendor's own ids.
5. **No panics, strict lints.** Follow the workspace clippy profile: no
   unwrap, no indexing, checked arithmetic, no `as`. Add `[lints] workspace = true`.

## Antelope Galaxy32 (`patchbay-antelope`)

The adapter talks to Antelope's Manager Server, the vendor daemon, over JSON
on TCP. Everything below was verified on a Galaxy32 with fw 8.24 and Manager
Server 1.8.19. For the full protocol, see the `antelope-galaxy32-linux` repo
(`docs/PROTOCOL.md` and `notes/2026-09-18_live-session-1.md`).

Its own crate and Architect extension (`features/patchbay/antelope`,
extension `patchbay-antelope`, studio#418), registered the way the Yamaha TF
is: `register()` from `ext::Antelope`'s `build` and from `fts-patchbay`'s
`main`s (views only on iOS). Its tests drive an in-process fake Manager
Server (`tests/fake_server.rs`, `tests/protocol.rs`), the extension beside
the core (`tests/extension.rs`) and the family alone (`tests/family.rs`).

```
discovery.rs   UDP multicast 239.192.5.8:5008 announces → dynamic control ports
protocol/      framing (u32 BE length incl. header) · ServerFrame (cyclic|single|notification) · Call ["m",[args],{kw}]
client.rs      Client: handshake (replays captured initialize_format), reader task,
               fire-and-forget send, (ext2,ext3)-correlated request, broadcast of cyclic/notifications
galaxy32/
  tables.rs    routing pages (outputs), source types (inputs), clock option tables, ext2 ids
  ops.rs       typed wire structs + pure call builders + Galaxy32 handle (get_/set_ ops, raw_call)
  afx.rs       AfxCatalog: effect types/fields parsed from the embedded server schema
  params.rs    path grammar, units (dB attenuation, pan 2..62, trims dBu), notification → events
  adapter.rs   Galaxy32Adapter: DeviceAdapter impl (RMW under a lock, read-back, event pump)
```

How the Galaxy32 maps to the generic model:

- **Router.** There are 19 output groups, one per routing page. `LINE_OUT0`,
  `MONITOR0`, `COM_REC0` / `COM_REC1` (DAW IN) and `DIGI_OUT0` / `DIGI_OUT1`
  (HDX) are examples. There are 18 input groups, one per source type:
  `LINE_IN0`, `COM_PLAY0`, `DANTE_IN0`, `MIXER_OUT0`, and so on. Type 18
  means no source. Group ids are the panel's own session-file ids.
  `set_routing` replaces a whole page, so `set_route` reads the page, changes
  one slot, writes the page and reads it back.
- **Params.** `mixer/{1-4}/{strip/{1-32}|master}/{level,pan,mute,solo,send}`,
  `mixer/{m}/reverb/*`, `monitor/{volume,mute,dim,mono}`,
  `trim/line_in/{control,1-32}`, `clock/{sync_source,sample_rate}` (enum,
  disruptive), `clock/{measured_rate,locked}` (read-only),
  `afx/strip/{s}/slot/{k}/effect` (enum index = effect type id),
  `afx/strip/{s}/slot/{k}/{field}` and the read-only stereo links
  `link/{adat,spdif,mixer,afx}/{pair}` (`get_*_links`, one flag per channel
  pair; `get_mixer_links` is exactly what the panel's startup
  `set_stereo_link(3, i, 1)` writes; also updated from `set_stereo_link`
  notifications).
- **AFX.** Inserting an effect allocates the lowest instance id that no strip
  uses, which is how the panel does it. Effect configs are positional
  `set_<name>_conf [type_id, inst_id, fields…]` calls taken from the schema.
  The server has no per-instance read-back yet, so field values are known only
  after a full `Galaxy32Adapter::set_afx_conf`, or after another client's
  write arrives as a notification.
- **Escape hatch.** Use `adapter.device().raw_call()` / `raw_request()` for
  methods that aren't modelled yet.

Quirks worth knowing:

- A device can announce more than one control endpoint. On 1.8.19 the
  loopback-only one streams only AFX meters and answers every `get_*` with a
  header-less `{"type":"single","contents":"","COMMAND_STATUS":"FAIL"}`.
  `discover_and_connect` probes the candidates best-first and keeps the first
  one that answers a read.
- Writes get no reply. A client does not receive notifications of its own
  writes, so confirmation must come from a read-back.
- **Mirror refresh** (`galaxy32/refresh.rs`). The mirror is kept current by
  our confirmed writes and other clients' notified writes (`set_mixer`,
  `set_reverb_config`, `set_stereo_link`, `set_trim_config`,
  `set_afx_order`, `set_<effect>_conf`, `set_panning_law`); monitor, clock
  and gains ride the cyclic state. The re-read is the safety net, per
  section: the 19 routing pages every 5 s (the panel's routing edits are
  not reliably notified), everything else once a minute, staggered one
  5 s tick apart. A section is read sooner after an AFX insert change, a
  notified change the mirror can't place, or a lost event (then the whole
  device). 295 requests a minute in steady state, down from 812 (66 every
  5 s), plus one per loaded AFX insert per minute in both.
- **Meters** (`galaxy32/meters.rs`) cost no request: the cyclic state
  already carries the panel's peaks (`peaks_meters_a`/`_b`, the two meter
  banks `pm_bank_src` selects; `peaks_mixer`, `peaks_adat`, `peaks_spdif`,
  `peaks_reverb`), as attenuation in dB below full scale, 96 the floor.
  Groups `bank_a`, `bank_b`, `mixer`, `adat`, `spdif`, `reverb_in`,
  `reverb_out`. Which sources the banks meter isn't decoded yet.
- The official panel doesn't refresh when other clients write. It keeps its
  cached state and resends a whole stale page or strip on the next edit.

Smoke tests:

```bash
cargo run -p patchbay-antelope --example galaxy_read         # read-only
cargo run -p patchbay-antelope --example galaxy_write_test   # guarded round-trips on cleared targets only
```

## Yamaha TF (`patchbay-yamaha-tf`)

`TfAdapter` talks RCP (text lines on TCP 49280) straight to the console.
Verified read-only on a TF1 (V4.55).

The first family that is its own crate and Architect extension
(`features/patchbay/yamaha-tf`, extension `patchbay-yamaha-tf`, studio#417):
`register()` adds `YamahaTfFamily` to the engine and the console view to the
window; `ext::YamahaTf` calls it from its `build`, and `fts-patchbay`'s
binaries call it from `main`. Its tests drive an in-process fake TF1
(`tests/fake_server.rs`) and the extension beside the core
(`tests/extension.rs`). `cargo run -p patchbay-yamaha-tf --example tf_read --
<addr>` reads a real console, read-only.

- **Params only.** Paths are `in/{ch}/…`, `stin/…`, `fxrtn/…`, `aux/…`,
  `matrix/…`, `stereo/…`, `sub/…`, `dca/…`, `mutegroup/…` and `scene/…`, e.g.
  `in/1/level`, `in/1/on`, `in/1/name`, `in/1/send/aux/7/level`. A TF1 has
  about 4400. Levels go down to `-inf` (fully down), which the CLI prints and
  accepts as `-inf` and JSON carries as the string `"-inf"`.
- **No router.** Over RCP the TF has no input, output or Dante patch, so the
  adapter has no port groups and `set_route` returns `Unsupported`.
- **Scenes.** `scene/current`, `scene/title` and `scene/modified` are read-only.
  `scene/recall` (write `A05` / `B22`) is **disruptive** and needs
  `--allow-disruptive`. After any recall the adapter re-reads everything and
  emits `SnapshotReplaced`.
- **Identity.** The TF reports no serial, so the hub passes
  `TfOptions::device_id` from the config entry: `yamaha:tf1:<serial or
  name>` (default entry `tf1` → `yamaha:tf1:tf1`). The id stays stable when
  the console's IP changes.
- **Discovery** (`discover_consoles`, `scan_targets`, `probe_console`). RCP
  has no announce, so without `addr` the hub probes TCP 49280 on every host
  of the machine's private IPv4 networks with a `/24` or longer prefix
  (interfaces `lo*`, `utun*`, `awdl*`, `llw*`, `bridge*`, `gif*`, `stf*`,
  `anpi*` skipped; own addresses, network and broadcast excluded; at most
  1024 hosts, 256 probes in flight, 600 ms connect timeout). An open port
  is confirmed with `devinfo productname` starting with `TF` — the only
  line the probe sends. The address found is cached in
  `<config stem>.state.json` beside the config (`{"discovered": {"tf1":
  "192.168.1.214:49280"}}`); the next start probes that address first and
  only rescans if it doesn't answer. After a drop the supervisor retries
  (cache first, then a rescan) with backoff.
- **Session.** The hub connects with `ClientOptions::keepalive = None`, so
  patchbay never sends `scpmode`; liveness comes from the read-only
  `devstatus runmode` ping.
- **Meters.** `meter/…` params, streamed while `meter/on` is set (see the
  adapter's docs). `DeviceAdapter::meters` sets it on each call and reads
  them in the shared shape: `meter/in/3/prefader` is channel 3 of group
  `in/prefader`, the stereo bus's `l`/`r` channels 1 and 2. The streams
  stop `meter_hold` (120 s) after the last call.
- Protocol research: `docs/patchbay/yamaha-tf-rcp.md`.

## Universal Audio Apollo (`patchbay-apollo`)

`ApolloAdapter` talks the **UA Mixer Engine** protocol: UA's own Mixer
Engine on macOS/Windows (one engine, every unit, TCP 4710) and
open-apollo's `ua_mixer_daemon` on Linux (one daemon per unit: 4710,
4810, …). NUL-terminated text commands (`get <path>[?recursive=1]`, `set
<path>/value <json>`, `subscribe`, `unsubscribe`), JSON `{"path","data"}`
replies and pushes, no request ids (replies are matched by path, in
order). Verified read-only against open-apollo (x16D, Twin X) and
against a dump of UA's engine 11.8.1 (x16D + an offline x4 Gen 2), which
the tests serve from an in-process fake (`tests/common/fake_engine.rs`).
open-apollo's GPL-2.0-only `ua-engine` crate is not used; the client is
written from the protocol.

```
protocol/   framing (NUL) · Command (text, JSON values) · Message (path/data/error, "multi") · tree (Node/Prop: type, value, values, min/max, readonly, enabled)
client.rs   Client: reader task, per-path FIFO correlation, sequence-numbered pushes, fire-and-forget set
discovery   Bonjour `_uamixer._tcp` + 127.0.0.1:4710+100n; probe = root + /devices + each /devices/<n> (read only)
apollo/
  unit.rs     identity: serial → DeviceHwID → config name; unit key for claims
  params.rs   the tree → params (kind/range/choices from each property), encode/decode, read-back tolerance
  routes.rs   /inputroutes + /outputroutes as a router
  adapter.rs  ApolloAdapter: read, subscribe, read-back writes, pushes → events, re-read on reshape
family.rs   ApolloFamily: endpoints, unit choice and claims
```

- **One entry per unit.** Defaults `apollo` and `apollo-2`. `serial` picks
  a unit (serial, hardware id, device name or model); else an entry keeps
  the unit it had (an open-apollo daemon can move port after a driver
  reload); else it takes the first unit no other entry holds. Offline
  units (`DeviceOnline` false) are not connected. Identity is
  `uaudio:<model>:<serial>`; open-apollo reports no serial (`N/A`, hardware
  id 1), so the entry's name stands in, as for the TF. With several units
  on one engine the root `SerialNumber` is ambiguous and `DeviceHwID` is
  used.
- **Params**, 1-based. The common controls have friendly paths:
  `input/<n>/{name,level,pan,mute,solo,stereo,io_type,active,front_selected}`
  (`io_type` is the Mic/Line/Dante input select),
  `input/<n>/preamp/{gain,phantom,pad,low_cut,phase,hiz}`,
  `input/<n>/send/<s>/{name,level,pan,mute}` (sends to AUX 1-2 then CUE
  1-4), `aux/<n>/{name,level,mute,mono}` (+ sends),
  `output/<n>/{name,io_type,active,source,mirror,mono,mute}`,
  `monitor/{name,level,mute,dim,mono,source,dim_amount,alt}`,
  `device/{name,model,online,24db_mode}`,
  `clock/{source,sample_rate,buffer_size,locked}`, `delay_comp`,
  `talkback/{on,master,mic,in_monitor}`, `cue/count`,
  `cue/<n>/post_fader`, `meters/{clip_hold,peak_hold,post_fader}`,
  `digital/toslink`, `dante/latency`, `engine/version`. **Everything
  else in the tree** is a param too, under the path its place gives it:
  collections singular and 1-based, names in snake case
  (`input/4/solo_safe`, `input/1/preamp/preamp_input_knob_steps`,
  `monitor/alt_mon_trim`, `device/bass_mgr_enable`,
  `engine/openapollo/pipewire/force_quantum`); a path two properties would
  share falls back to the raw name. Not params: meters, the `…Tapered`
  0..1 companions (levels are written in dB), node `Type` tags, and the
  I/O matrix (the router). Kinds, ranges and options come from the
  property's own description; a number that isn't a level (Hz, BPM, %)
  is text in and out, its unit in the label. `readonly` or
  `enabled: false` (e.g. +48V with a Hi-Z jack in) is read only, and so
  is what the engine owns (identity, capabilities, loads, status) and
  every property whose write is an action (session, snapshot, preset,
  scene, undo, sleep). **Disruptive** (writes need `--allow-disruptive`):
  clock source, sample rate, buffer size, delay compensation, cue count,
  TOSLink format, Dante latency, +24 dB mode, the PipeWire overrides,
  sample-rate conversion, and +48V. The text `default` is refused (the
  daemon reads it as "reset").
- **Meters on demand** (`apollo/meters.rs`). Each input, aux and output
  strip has `…/meters/0/{MeterPeakLevel,MeterClip}` (dB, -77 the floor;
  a clip flag). The engine sends them only to a subscriber, at ~33 Hz and
  only when they move, so `DeviceAdapter::meters` subscribes them on the
  first call and unsubscribes 10 s after the last; the first call answers
  `live: false` with the readings at the floor. Groups `input`, `aux`,
  `output`, 1-based, labelled with the strip's name.
- **Router: the I/O matrix**, on the engine's first unit only (on a
  multi-unit engine it is the engine's). `DAW_IN` (one channel per
  `/inputroutes` entry) takes sources `IN.<IOType>` (`IN.MicLineHiZ`,
  `IN.Dante`, `IN.CtrlRoom`, …); destinations `OUT.<IOType>` take
  `DAW_OUT` (playback) channels from `/outputroutes`. Routing a playback
  channel to a destination first clears any other playback channel sent
  there. CUE/HP/monitor sources and output mirrors are enum params
  (`output/<n>/source`, `output/<n>/mirror`, `monitor/source`), not
  crosspoints. On open-apollo the matrix is held by the daemon only; the
  driver's channel layout does not change.
- **Writes** are `set` (no reply) then `get …/value` until the engine holds
  the value (levels within 0.5 dB: preamp gain is whole dB), up to 2 s;
  otherwise `NotConfirmed`, with the held value in the event.
- **Events** from `subscribe <property>/value` for every mapped property
  and matrix entry (pushes are sequence-numbered so an old push never
  overwrites a newer read-back). An `IOType`, `Stereo`, `HiZ` or `Active`
  change, or `/ClockSourceListChanged`/`/SampleRateListChanged`, re-reads
  everything and emits `SnapshotReplaced`. `DeviceOnline` false emits
  `Offline`.
- **Discovery** probes this machine's engine ports and Bonjour; under
  `PATCHBAY_LAN=off` neither (the loopback daemons drive real hardware).

```bash
cargo run -p patchbay-apollo --features server --example apollo_read             # read-only; 127.0.0.1:4710 and :4810
cargo run -p patchbay-apollo --features server --example apollo_dump -- --raw    # the engine's own tree, JSON
```

## Dante (`patchbay-dante`)

The whole Dante network is **one** `DeviceAdapter` (`DanteNetworkAdapter`,
id `dante:network:<config name>`) — the Dante Controller matrix:

- **Router.** Every device with RX channels is an output group, every device
  with TX channels an input group; group id = the Dante device name (what
  subscriptions reference on the wire). Channel `n` of a group is Dante
  channel `n + 1`. A subscription is a crosspoint
  `rx-device:ch ← tx-device:ch`, e.g. `Apollo-x16D:10 ← Galaxy32:51`. The
  source is matched by TX channel **name**, as the subscription stores it.
  A subscription to a device that isn't on the network (e.g. an offline
  laptop) has no crosspoint source but stays visible in
  `<rx-device>/rx/<n>/subscription`.
- **Params** per device `<d>`: `<d>/name` and `<d>/{tx,rx}/<n>/name`
  (writable through inferno-net's `set_device_name` / `set_channel_name`;
  channel renames only up to channel 255 — ARC carries one byte),
  `<d>/model`, `<d>/address`, `<d>/reachable`, `<d>/sample_rate`,
  `<d>/latency_us`, `<d>/rx/<n>/subscription` (`channel@device`),
  `<d>/rx/<n>/status` — all read-only. Gain isn't readable over ARC, so it
  isn't exposed; sample rate and latency are read-only for now (a
  sample-rate change would be disruptive).
- **Writes** (`set_route` → `add_subscription` / `remove_subscription`,
  renames) are validated (Dante name rules), then confirmed by polling an
  ARC read-back — ARC acknowledges before the device applies. They are
  tested only against the in-memory fake (`DanteControl` is a trait; the
  real one is `InfernoControl`).
- **Discovery.** Connect is an 8 s mDNS browse (hardware answers lazily);
  no device → *not found*. A background task re-browses every 30 s; a
  device is dropped after 2 consecutive missed browses; any change emits
  `SnapshotReplaced`; an empty network emits `Offline` (the hub then goes
  back to discovering). `snapshot()` always reads every device over ARC.
- **Why one adapter, not one per box.** A subscription's source is another
  box's TX channel, and crosspoints are per adapter. One network adapter
  keeps every subscription a plain crosspoint and fits the hub's
  one-supervisor-per-config-entry model, so no dynamic "device provider"
  concept was needed. The Galaxy32's own Dante card shows up here as
  device `Galaxy32`, separate from the `galaxy32` Antelope adapter (linking
  the two views by name is future work).
- **Shared with the grid.** `scan()` and `InfernoControl` also back the
  existing `dante_network` / `dante_subscribe` / `dante_unsubscribe` RPCs
  (`features/patchbay/src/dante_net.rs` only converts to the proto types).
- Everything is pure Rust (inferno-net); it builds and runs on macOS.

## System Audio (`system-audio`)

The machine's own audio system appears as a **read-only** device
(`features/patchbay/src/devices/system_audio.rs`): id
`host:coreaudio:<name>` on macOS (`patchbay-host-coreaudio`'s
`CoreAudioBackend`), `host:pipewire:<name>` elsewhere (the existing
PipeWire engine's graph mirror, polled; engine behaviour unchanged).

- **Params** (all read-only): `backend`, `summary/{devices,apps,playing,
  recording}`, `default/{output,input}`,
  `device/<uid>/{name,kind,inputs,outputs,sample_rate,transport,
  manufacturer,running}`, `app/<pid>/{name,bundle_id,pid,playing,
  recording}` (PipeWire keys are `node.name`).
- **No router.** No port groups; `set_route` → `Unsupported`, writes →
  `ReadOnly`. Host events (hot-plug, apps starting to play) become
  `SnapshotReplaced` (debounced 250 ms).
- **Why an adapter and not a `host` RPC section.** The requirement today is
  presence and inspection — `device list`, `device show/params --json`, the
  Devices tab, events, failure isolation — and the adapter path gives all of
  it with no new wire surface. The host graph (mixing, many-to-many links)
  doesn't fit router semantics, so routing isn't mapped at all; when host
  links land (`docs/host-backends.md` milestone 3) they get their own RPC
  section over `patchbay-host` types and this entry stays the summary.

## In the app: hub, RPC, CLI, UI

Humans (desktop app, browser remote) and agents (`patchbay device … --json`)
use the same surface: `PatchbayService` in `patchbay-proto`.

```
features/patchbay/src/                 (paths below are relative to this)
  proto/devices.rs                      wire types: DeviceSummary, DeviceView, ParamView,
                                        DeviceParamValue/Kind, DeviceEventWire, DeviceConfig,
                                        DeviceSettingSnapshot, DeviceRestoreReport, FamilyInfo
  family.rs                             the family contract: DeviceFamily, Families, ConnectCtx,
                                        ConnectError, register
  server/devices/registry.rs            the built-in families (one DeviceFamily per kind), in
                                        default-list order
  server/devices/cache.rs               DiscoveryCache: last-found address of auto-discovered
                                        devices (<config>.state.json)
  server/devices/system_audio.rs        the host audio system as a read-only device
  server/devices/hub.rs                 DeviceHub: supervision, events, calls, snapshots
  server/devices/wire.rs                patchbay-device ↔ proto conversion
  server/plan/devices.rs                pure snapshot capture + restore planner
  ui/devices/                           the device views (generic view, consoles)
  server/devices/meters.rs              device meters → DeviceMetersView
apps/patchbay/src/cli_device.rs         `patchbay device …`
apps/patchbay/src/cli_meters.rs         `patchbay device meters`, `patchbay meters`
```

- **Defaults.** With no `devices` section the hub starts one entry per
  family, all auto-discovered, in registration order: the built-ins
  `system-audio` (kind `system-audio`) and `dante` (`dante`), then the
  registered families' (`galaxy32`, `antelope-galaxy32`; `tf1`,
  `yamaha-tf`; in every Patchbay app, in the order each app registers
  them). Each comes from the family's `DeviceFamily::defaults`.
- **Config.** A styx `devices` section replaces the defaults:
  `devices ({name galaxy32, kind antelope-galaxy32, serial "4202524000109"}
  {name foh, kind yamaha-tf, addr "192.168.1.214"} {name dante, kind dante,
  enabled false})`. `serial` and `addr` are optional and pin one unit or
  endpoint. `enabled false` (or the older `disabled true`) keeps an entry
  without connecting. `PATCHBAY_DEVICES=off` turns the device layer off.
- **States** (`DeviceLinkState`): `searching` (auto-discovery running,
  nothing found yet), `connecting` (pinned `addr`, first attempt),
  `online`, `not found` (discovery found nothing; retried in the
  background), `offline` (was reached before, or a pinned/known endpoint
  refuses; retried), `disabled`. Connect functions return
  `ConnectError::NotFound` vs `::Failed` to tell *not found* from
  *offline*.
- **Supervision.** Each entry gets a task that connects, forwards events to
  the `device_events` stream and reconnects with backoff (2 s doubling to
  60 s) after a drop or a failed discovery. A device being offline or not
  found only fails calls to that device — never the others, never
  startup. The device layer doesn't depend on the PipeWire engine, so it
  runs on macOS too (`patchbay serve` there, no window needed).
- **Addressing.** Every `id` argument accepts the full id, the config name,
  or a unique case-insensitive substring of id, model or serial. Router
  channels are 0-based on the wire and 1-based for humans
  (`DIGI_OUT0:17`).
- **RPC.** `list_devices`, `device`, `device_params(prefix)`,
  `set_device_param(…, allow_disruptive)`, `set_device_route`, the
  `#[subscribe] device_events` stream, and `save_/list_/delete_/diff_/
  restore_device_snapshot`. These are methods on `PatchbayService` rather
  than a sibling service. Each architect service is its own vox client, and
  `establish` negotiates one service per link, so a sibling service would
  need an extra connection and client in every shell (desktop, web, CLI).
  Device failures come back as `PatchbayError::Device { code, message }`,
  where `code` is stable for agents (`offline`, `disruptive_write`,
  `read_only`, `unknown_param`, `ambiguous_device`, …).
- **Writes** return the device's read-back: the param after
  `set_device_param`, the crosspoint after `set_device_route`.
- **Meters** (`device_meters(id)`, `all_device_meters`;
  `server/devices/meters.rs`): `DeviceMetersView{id, name, live, signal,
  clipping, readings: [{group, channel, label, peak_db, clip, signal}],
  error}`, `peak_db` null when silent. On demand, so poll while showing
  them. CLI: `patchbay device meters <id> [--watch] [--json]` (per
  channel, a bar from -60 dBFS) and `patchbay meters [--watch]` (signal /
  clip counts per device, the clipping channels named). The Mix page
  draws a dot per channel (dim, green with signal, red clipping),
  polling once a second while it is open.
- **Snapshots** live in the config (`device_snapshots`). Each one stores
  the writable params and all crosspoints by stable path, filtered by
  include/exclude prefixes. Prefixes match whole segments, so
  `mixer/1/strip/1` does not match strip 16. Route paths are
  `route/<OUTPUT_GROUP>/<n>`, so `--include route/DIGI_OUT0` works. A
  restore reads the device, plans with `plan::devices` and writes only
  what differs. It skips read-only and missing targets, and skips
  disruptive params unless `allow_disruptive` is set. Disruptive writes go
  first (a scene recall or clock change lands before the fine params) and
  every item gets a status. `diff` is the same plan with nothing written.

## Derived port names

An interface's `PipeWire` channels are named after what is actually on
them, from the device's own live routing: the Galaxy's `capture_AUX4`
(or `capture_5` under the `pro-audio` profile) reads `DAW In 5 · Evo DI 1`
because DAW IN 5 is routed from ADAT IN 1, which the user named "Evo DI 1".

```
src/naming.rs                    the family side: PortNamer, build_side (one label + pair
                                 builder for every family), lr_split / pair_name, aux_channel
src/server/devices/naming.rs     the engine side: a task per online device re-derives on
                                 RouteChanged / SnapshotReplaced / relevant ParamChanged
                                 (300 ms debounce); PortNaming → aliases against the live graph
src/proto/naming.rs              DerivedNames / DerivedSide / DerivedChannel / DerivedPair,
                                 DevicePortNames (the `port_names` view), ChannelNameEntry
antelope/src/galaxy32/naming.rs  GalaxyNamer        apollo/src/apollo/naming.rs  ApolloNamer
apps/patchbay/src/cli_names.rs   `patchbay names show|refresh|set|channels`
```

- **A family opts in** with `DeviceFamily::port_namer`. Its `derive` gets
  the device's `current()` snapshot and patchbay's channel names and
  returns, per side (capture / playback), what each host-node channel
  carries. Read only: a namer never writes to the device.
- **Label format**, number first so ordering stays obvious, one format for
  every family:

  | case | label |
  |---|---|
  | named source | `DAW In 5 · Evo DI 1` |
  | unnamed source | `DAW In 6 · Line In 9` (the vendor's default name) |
  | unrouted | `DAW In 16 · —` |
  | playback, nothing known | `DAW Out 4`; unnamed but routed: `DAW Out 26 · → Line Out 26 +1` |
  | Apollo, renamed strip | `In 1 · MIC/LINE/HIZ 1 · Guitar 1 DI` |
  | a stereo pair, as one thing | `DAW In 7–8 · Sphere (L/R)` |
  | each port of that pair | `DAW In 7–8 · Sphere L` / `DAW In 7–8 · Sphere R` |

  A pair's name is the shared base of L/R names (`Sphere`), a range for
  consecutive numbers (`AFX Out 7–8`), else `A / B`, part by part across
  ` · `.
- **Stereo pairs**, strongest evidence first (an even channel and the next
  one): the device's own link (`device`: Galaxy `link/*`, Apollo strip
  `Stereo`), a source that is stereo by nature (`inherent`: a Galaxy mixer
  bus), the kernel's channel map naming them L/R (`map`: io_map `MON
  L`/`MON R`), and only when the device gives no link, channel names
  ending in L/R (`name`: `Sphere L`/`Sphere R`, `GTR 1L`/`GTR 1R`). A
  channel the device links elsewhere never pairs by name. A device's
  explicit "not linked" counts as no link (the Galaxy's S/PDIF reads
  unlinked, its L/R names still pair it). Every port keeps its own alias,
  so single ports stay addressable; the pair's ports end in ` L`/` R` with
  one base, which the canvas already draws as one row and wires 1:1 as a
  unit.
- **Matching a device to its nodes: the ALSA card id**, `alsa.id` (or the
  card in `object.path`, `alsa:acp:Galaxy32:…`), kept on `PwNode.alsa_card`.
  Node names carry the PCI path and the profile
  (`alsa_input.pci-0000_6f_00.0.multichannel-input` becomes
  `…pro-input-0` after a profile change; the x16D's gains a `.25`
  suffix after a re-probe) and port names follow the profile
  (`capture_AUX0` vs `capture_1`); the card id survives all of it. Derived
  aliases are computed against the live graph every time they are read and
  never stored, so a node that appears later is named the moment it does.
  Galaxy: card `Galaxy32`. Apollo: the card whose
  `/proc/asound/card*/io_map` `model` line is the daemon's `device/model`
  (`Apollo x16D` → `x16D`, `Apollo Twin X` → `X`), re-found on every
  derivation, so card renumbering is harmless. Two units of one model are
  not told apart yet.
- **User aliases win.** `aliases()` returns the user's aliases, then the
  derived name of every port the user has not named; route planning
  (`routes`) resolves against the same set. Derived names never enter the
  config's `aliases`.
- **Channel names are patchbay's** (`channel_names` in the config, keyed
  `<GROUP>:<1-based channel>`, e.g. `ADAT_IN0:1`). A family may import its
  vendor's names (`PortNamer::import_names`): once, when the config has
  none for the device, and on `names refresh --import`; an import never
  overwrites a name. `names set galaxy32 ADAT_IN0:1 "Bass DI"` renames and
  re-derives at once.
- **Galaxy32.** `capture_<n>` is DAW IN `n` (`COM_REC0`/`COM_REC1`),
  named after its routed source; `playback_<n>` is DAW OUT `n`
  (`COM_PLAY0`/`COM_PLAY1`), named by the user, else by where the device
  sends it (`feeds` in the JSON lists every destination). Names are imported
  from the Antelope panel's `persistence.JSON`
  (`~/.local/share/open-antelope/.AntelopeAudio/galaxy32/`, override
  `PATCHBAY_ANTELOPE_PERSISTENCE`; `TMP_ROUTING.routing_matrix[].channels[]`,
  read only, never written: the panel rewrites it). Placeholders (`9`,
  `M`, `O1`) are not names. Routing changes made from the panel reach
  patchbay as notifications or through the adapter's 5 s re-read, then
  re-derive.
- **Apollo.** `/proc/asound/card<N>/io_map` (open-apollo's driver) says
  what the kernel actually streams on each ALSA channel, so its name
  **wins** (`DANTE 3`, `MIC/LINE/HIZ 1`, `MON L`). The daemon's
  `/inputroutes` names the strip feeding it (`IN.<IOType>` channel `k` →
  the `k`-th input strip of that type); a strip the user renamed adds its
  name, and its `Stereo` flag pairs it. Playback names come from io_map's
  `play:` section; `feeds` are the `/outputroutes` destinations.
- **Follow-ups.** The Yamaha TF slots in as a `PortNamer` for its USB
  node (card `TF`) once its input patch is readable. A pair is shown and
  wired as one row on the canvas through its `… L`/`… R` port names; named
  routes (`routes`) and `connect_one_to_one` still address single ports
  (a pair endpoint is not modelled). A bank with most channels named stays
  grouped on the canvas, so its pairs show when the bank is expanded.

```bash
patchbay names show "Galaxy 32" --json      # derived channels, pairs, ports + the user's alias beside each
patchbay ports "Galaxy 32" --json           # every port of both Galaxy nodes, with its alias
patchbay names refresh galaxy32 --import    # re-import missing panel names, re-derive
patchbay names set galaxy32 ADAT_IN0:1 "Bass DI"
```

## Adding an adapter

1. Implement `patchbay::family::DeviceFamily` for the family: its config
   `kind`, its `info` (label, platforms, whether it discovers), its
   `defaults` for a config with no `devices` section, and
   `connect(DeviceConfig, ConnectCtx)` returning
   `ConnectError::NotFound` / `::Failed`. Register it with
   `patchbay::family::register(Arc::new(MyFamily))`, or with its views
   in one call, `register_with_views(family, views)` (one kind, both
   registries; the engine warns at start about a family with no views or
   views with no family), before the engine starts (a family extension
   does it from its `build`; the engine reads
   the registrations once, at start, after the built-ins in
   `server/devices/registry.rs`, and one of the same kind replaces the
   built-in). `ConnectCtx::cache()` is the shared `DiscoveryCache`:
   `get` the address discovery last found, `remember` a new one, `forget`
   one that stopped answering. The hub catches a panic in `info`,
   `defaults`, `connect` or the adapter's `subscribe`/`info`: the family
   shows as unavailable, or the connect as failed and retried. The hub,
   RPC, CLI, UI and snapshots then work without further changes, and
   `patchbay families` lists it. The family crate's `register()` is one
   line, `patchbay::register_family!(family: …, views: …)`, which does the
   right thing for whichever of the crate's `server`/`ui` features are on.
   A family's views draw with `patchbay::ui::kit` and write with its
   `ParamWriter` (`use_param_writer()`: a param on the device the page
   shows, nothing wider); its info is `FamilyInfo::linked`.
   Tests: `ConnectCtx::in_memory()` (feature `test-util`) runs `connect`
   without an engine (`patchbay-yamaha-tf`'s `tests/family.rs`);
   `server/devices/family_tests.rs` drives the hub through a fake family;
   `tests/family.rs` registers one from outside the crate. A config that
   names a kind no family in this app connects says so ("no device family
   for kind 'yamaha-tf' in this app: the extension that adds it is not
   installed"); the core keeps no list of extension families, so a family
   leaving the core edits nothing there. On a phone no family runs, and
   the message says the device connects on the machine that runs it.
2. Keep modules private and expose a small `pub use` surface from `lib.rs`:
   the adapter type, discovery, a typed ops handle and a raw escape hatch.
3. Split the code into layers the same way: **protocol** (pure, unit-tested
   against captured bytes) → **client** (one connection, reader task,
   request correlation, broadcast of unsolicited frames) → **device ops**
   (typed, 1:1 with the wire) → **adapter** (the generic mapping plus the
   contract above).
4. Capture real traffic into `tests/fixtures/` and test encoders byte-exact
   against what the vendor's own software sends. Test the adapter against an
   in-process fake server. `features/patchbay/antelope/tests/common/fake_manager.rs`
   is the template.
5. Live testing: read-only first. Write only to targets the operator has
   cleared, and always restore them: read, write, verify, restore, verify.

