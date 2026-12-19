# M0 findings — Surge XT CLAP probe

*Date: 2026-12-19. Machine: Linux, Surge XT 1.3.4 (`/usr/lib/clap/Surge XT.clap`), Rust 1.98.1.*
*Probe: `cargo run --bin m0-probe -- <subcommand>`. Implementation: `host/` (`surge-seq-host`).*

M0 asked: load Surge XT CLAP, enumerate its parameters, load a factory `.fxp` via
CLAP state, render a note plus a frame-stamped parameter change offline to WAV
without an audio device, and settle patch-state loading, parameter-event timing
and the alias key format.

All four work. The main surprises: Surge XT's CLAP state is *not* a `.fxp` file
(it needs the `sub3` blob inside the `.fxp`), and Surge quantises every CLAP
event (notes and parameters) to its internal 32-sample block grid.

## 1. Plugin shape

```
$ m0-probe descriptors
id=org.surge-synth-team.surge-xt name=Surge XT vendor=Surge Synth Team version=1.3.4

$ m0-probe info
audio input ports:  [2] (channels per port)
audio output ports: 3 total
  #0 name="Output" channels=2 main=true
  #1 name="Scene A" channels=2 main=false
  #2 name="Scene B" channels=2 main=false
note input port #0: name="JUCE Note Input" dialects=NoteDialects(CLAP | MIDI | MIDI_MPE) preferred=Some(Clap)
params: 775
latency: 0 samples   (see note below)
state extension: true
```

- **Audio ports:** one stereo input port (fed zeros; Surge has an audio-input
  oscillator) and three stereo output ports. Port 0 `Output` is the main mix;
  ports 1/2 are per-scene outputs and are not used by our design (one instance
  per track, Scene A active).
- **Note port:** one input port, `JUCE Note Input`, supports CLAP/MIDI/MIDI_MPE,
  prefers CLAP. The probe sends CLAP `note_on`/`note_off` with
  `Pckn::new(0, 0, key, 1)` (port 0, channel 0, note id 1).
- **Parameters:** 775 parameters, same count before and after loading a patch.
  - All have `min=0.0`, `max=1.0`; values are normalised floats (use
    `value_to_text` for display, e.g. `-2.03 dB`, `523.25 Hz`, `Wavetable`).
  - CLAP IDs are 32-bit numeric hashes (e.g. Global Volume = `3484083994`,
    A Filter 1 Cutoff = `4092842705`), not names. See §4 for the name key format.
  - `ParamInfo.default_value` is reported as `0.0` for every parameter, so it
    is not usable; snapshot `get_value` after instantiation / state load.
  - Flag distribution: 336 `IS_AUTOMATABLE | IS_MODULATABLE`, 234 also
    per-channel/per-key/per-note-id/per-port modulatable, 204
    `IS_AUTOMATABLE` only, 1 with no flags (`Bypass Surge XT`).
  - Modules are groups like `/Global & FX/` (220), `/A LFOs/` (156), `/A
    Oscillators/` (36), `/A Filters/` (12), `/B …`, `/Macros/` (8).
- **Latency:** extension is present. Querying it *before* activation makes
  Surge log `[plugin HOST_MISBEHAVING] It is wrong to query the latency before
  the plugin is activated` and returns 0; Surge reports 0 latency anyway. In
  the live host query it after activation (or ignore; it is 0).
- **Block-size caveat:** Surge's CLAP wrapper prints an "Audio Input Latency"
  warning if the audio input block is not a multiple of 32 samples (we pass
  the input port, so keep host blocks multiples of 32).
- **State:** state extension present (`load`/`save`). No other interesting
  extensions required by the probe.

## 2. Patch state loading (factory `.fxp`)

Surge XT's `setStateInformation` (`SurgeSynthProcessor.cpp`) calls
`SurgeSynthesizer::loadRaw`, which accepts Surge's native patch blob: either
the binary `sub3` format from `SurgePatch::save_patch` or an XML `<patch>`
document. It does **not** accept a JUCE `.fxp` file as-is.

A factory `.fxp` is a JUCE FXP wrapper around one chunk. In `Bass 1.fxp`
(27 370 bytes):

- bytes 0.. `CcnK … FPCh …` — FXP header with preset name;
- at offset 60 the chunk data starts with the tag `sub3`;
- the four bytes immediately before `sub3` (offset 56) are a **big-endian
  `u32` payload length** (`27 310` for `Bass 1.fxp`), and the `sub3` blob is
  exactly that many bytes (the rest of the file).

`m0-probe --patch FILE` now detects raw `sub3`, raw XML, or an FXP (`CcnK`),
extracts the length-prefixed `sub3` payload and passes it to CLAP
`state.load`. Verified with `Basses/Bass 1.fxp`: 58 of 775 parameter values
differ from the init patch (e.g. `A Osc 1 Type` Classic → Wavetable, `A
Octave` 0 → -1, `A Filter Configuration` Wide → Serial 2, `A Osc Drift` 0 →
17.68 %, `A Volume` -3.00 → -4.06 dB). Passing the raw XML extracted from the
same `.fxp` produces the same 58 changes.

**Live patch loads:** while the plugin is active, `state.load` enqueues the
patch (`enqueuePatchForLoad`) and Surge applies it on the audio thread in
`processControl()` at the next internal block. `loadRaw` calls `stopSound()`
and retriggers held notes (Surge's normal patch-change behaviour). So patch
changes are not sample-accurate events in the stream; plan patch switches at
cycle boundaries, not mid-phrase on a sounding track.

## 3. Offline render

`m0-probe render --seconds 1 --out out.wav` instantiates, activates at 48 kHz
with `min_frames_count == max_frames_count == block` (default 512), drives
`process()` in fixed blocks, and writes a stereo float32 WAV plus
`out.wav.json` metadata (sr, block, frames, latency, peak,
first_nonzero_frame, param_events).

- Init patch, note 60 velocity 0.8 at frame 0: peak 0.369, 1 s rendered in
  ~0.1 s including plugin load (debug build).
- Factory patch `Basses/Bass 1.fxp`, note 36 at frame 512 with cutoff
  parameter change at frame 8000: peak 0.330, clean WAV.
- No audio device / PipeWire involvement at all.

## 4. Event timing and determinism (important for M1)

### 4.1 Surge quantises all CLAP events to a 32-sample grid

Surge XT runs its DSP in fixed blocks of `BLOCK_SIZE = 32` samples
(`SURGE_COMPILE_BLOCK_SIZE`). In the CLAP wrapper (`SurgeSynthProcessor.cpp`,
`clap_process`) events are drained only when `blockPos == 0`:

```cpp
while (nextevtime >= 0 && nextevtime < s + BLOCK_SIZE && currev < evtsz) {
    process_clap_event(...);
}
```

`nextevtime` is relative to the start of the host process call. With host
blocks that are multiples of 32 (and the first block at frame 0), an event
stamped for frame `F` is applied at the start of the internal block containing
it:

```
effective_frame = floor(F / 32) * 32        // 0..31 samples EARLY, never late
```

At 48 kHz this is up to 0.65 ms early. Verified with deterministic renders
(see below) by diffing a reference render against one with an event at `F`:
the first differing sample was exactly `floor(F/32)*32` for both parameter and
note-off events:

| requested `F` | first differing frame |
|---|---|
| 992, 1000, 1023 | 992 |
| 1024, 1039, 1040, 1055 | 1024 |
| 1056, 1087 | 1056 |
| 1088 | 1088 |

Note-on showed the same grid (note-at 992/1000/1023 all produced bit-identical
WAVs whose first non-silent frame is 992; 1024/1039/1040/1055 start at 1024;
1056/1087 at 1056; 1088 at 1088).

**Host block size must be a multiple of 32.** With non-multiple blocks the
host-block start can land between grid boundaries, and the first `blockPos==0`
inside the call is the next multiple of 32: e.g. with `--block 100`, an event
at frame 1000 (or 1001…1023) was applied at 1024 instead of 992, i.e. up to 31
samples late. Use 256 or 512 frame blocks (the plugin's `max_frames_count`
must equal the block size, as in the probe).

Consequence for M1's "onsets at requested frames within one sample": not
attainable through Surge XT CLAP at sub-block resolution. Options:
1. accept the grid (0–31 samples early, deterministic and identical for all
   events in the same 32-sample block);
2. quantise event stamps ourselves to the nearest grid point (`F + 16`-style)
   for at most ±16 samples error;
3. schedule at `F + 31` (never early, 0–31 late) if early flams matter;
4. align all musical events so they are generated on 32-frame boundaries
   anyway (at 48 kHz, 32 frames = 2/3 of a 1/64 note at 120 BPM; not generally
   aligned).

This policy should be settled in M1; the host's event dispatch and the
`late_event` reporting must account for it.

### 4.2 Determinism requires oscillator retrigger

The init patch has `A Osc 1 Retrigger = Off` (CLAP id `3365237974`, value
`0.0`). With retrigger off, oscillators free-run, so every fresh instance
starts a note with a different phase: repeated identical renders are **not**
bit-identical, their waveforms differ, and the first sample above `1e-6`
fluctuates by tens of samples (e.g. note-at 1024 gave first audible frames
1048, 1074, 1114 in three runs). That is phase randomness, not event timing;
don't measure timing with thresholded onset detection on a free-running patch.

Setting `A Osc 1 Retrigger` to `1.0` (via a parameter event at frame 0,
before the note) makes renders bit-identical (same MD5 across runs) and the
note onset sits exactly on the event's 32-sample grid point. For patches
using oscillators 2/3, set their retrigger params too (or accept free-running
phase). Any timing regression test must pin this.

## 5. Parameter alias key format

Wire protocol and probe use numeric CLAP IDs (`u32`). For YAML and pattern
calls we need stable, human-readable keys; the host reports a parameter list
(id, name, module, min/max/value/text) and can map keys to IDs.

Rule that works on all 775 Surge XT 1.3.4 parameters with **zero collisions**:

- lower-case and split the CLAP display name into alphanumeric tokens, join
  with `/`;
- Scene A params (modules `/A …/`): drop the leading `A` token, so scene A is
  the unprefixed default;
- Scene B params (modules `/B …/`): drop leading `B`, prefix with `b/`;
- `/Global & FX/` names that start with `Global`: move `global` in front
  (`global/volume`);
- everything else uses its token path as-is (e.g. `active/scene`,
  `fx/a1/param/1`, `m1`).

Examples (these match the design doc's YAML examples):

| display name | module | canonical key | CLAP id |
|---|---|---|---|
| A Filter 1 Cutoff | /A Filters/ | `filter/1/cutoff` | 4092842705 |
| A Waveshaper Drive | /A Common/ | `waveshaper/drive` | 1243907205 |
| A Volume | /A Common/ | `volume` | 3446465720 |
| B Volume | /B Common/ | `b/volume` | 894308759 |
| Global Volume | /Global & FX/ | `global/volume` | 3484083994 |
| A Osc 1 Type | /A Oscillators/ | `osc/1/type` | 3553863657 |
| A Osc 1 Retrigger | /A Oscillators/ | `osc/1/retrigger` | 3365237974 |
| A Amp EG Attack | /A Envelopes/ | `amp/eg/attack` | 2005836581 |

YAML `aliases:` maps a pattern-facing name to one of these keys; unknown keys
are validation errors reported with the parameter list at hand. Numeric CLAP
IDs remain available internally; `m0-probe params --json FILE` dumps the full
list (index, id, name, module, min, max, default, value, text, flags) for
building the host-side table.

## 6. Reproduce

```sh
cargo build --bin m0-probe
P=./target/debug/m0-probe

$P descriptors
$P info --logs
$P params --filter 'filter/1/cutoff'
$P params --patch '/usr/share/surge-xt/patches_factory/Basses/Bass 1.fxp' --json /tmp/params.json

# Offline render (deterministic: retrigger on before note-on)
$P render --seconds 1 --out /tmp/init.wav
$P render --seconds 0.5 --block 512 --note 36 --note-at 512 --note-len 12000 \
   --patch '/usr/share/surge-xt/patches_factory/Basses/Bass 1.fxp' \
   --param '3365237974=1.0@0' \
   --param '4092842705=0.9@8000' \
   --out /tmp/bass1.wav
```

## 7. Remaining open items

Settled here: `.fxp` state loading, parameter-event timing/grid, alias key
format, latency (0), Surge's 3-output/1-input port shape.

Still open for M1+: M1 timing policy for the 32-sample grid; audio backend
(JACK via PipeWire vs `cpal`); limiter; CPU headroom with N instances at
128/256 frames; live patch-change behaviour at cycle boundaries; exact YAML
field names; follow-action scope; pattern v1 scope and conformance vectors.
