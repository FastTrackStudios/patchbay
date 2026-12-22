# Signal flow: following any input to any output

Patchbay knows four kinds of connection: a device's crosspoints, Dante
subscriptions, the driver between an interface and this computer, and
`PipeWire` links. The signal-flow graph joins them, so one question has one
answer: where does this channel come from, and where does it end up?

## Using it

- **App**: *Flow* in the rail. Click a channel, a source or a search result:
  its path shows on its own, from where it starts to everywhere it ends.
  *Only this path* off keeps the rest of the rig, dimmed. With nothing
  selected, the panel lists every broken connection by reason.
- **CLI**: `patchbay trace <channel|source> [--up|--down]`, and
  `patchbay trace --problems` for every broken connection. `--json` prints
  the ends and every hop.

A channel is an id (`galaxy32/ADAT_IN0:1`, `host/REAPER:in1`; 1-based), a
name (`Kick In`), or part of either.

## Sources

A source is something being recorded and the channels that are it:

```sh
patchbay source set "Acoustic guitar" \
  "Mic L=galaxy32/ADAT_IN0:3" "Mic R=galaxy32/ADAT_IN0:4" "DI=Evo DI 1"
patchbay trace "Acoustic guitar" --down
```

In the app: *new source*, then click its channels. Its colour follows them
through the rig. Sources are stored in the config (`sources`) by point id
and change no routing. A member whose device is off stays a member.

## What stops a signal

A stop is an edge with a reason, never a missing edge:

- *muted* / *fader down*: a mixer strip or its master (a choice);
- *broken*: a Dante subscription whose device or channel is gone, or that
  Dante has not connected (a fault). ARC status 9, 10 and 14 are connected;
  **1 is unresolved**.

## What it can't see

- A console's own patching. The TF1 and Dante stage boxes show their network
  channels only.
- The Apollo console's monitor mix (input strips into the monitor outputs).
- An app's inside: REAPER's inputs and outputs are not joined.
- Pan, solo and sends.

The Dante part comes from the last scan, refreshed in the background once it
is 30 seconds old. `--rescan` / *rescan Dante* waits for a new one.

## Adding a device family

`DeviceFamily::topology` says what the crosspoints don't: inserts and mixers
(`Unit`, `Hop`, with why a hop passes nothing), and which groups are its
Dante ports and which the computer records and plays. The core never names a
model. See `patchbay::topology` and the Galaxy32's
(`antelope/src/galaxy32/topology.rs`).
