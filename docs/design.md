# Surge-Seq — Application Design Summary

*Status: design agreed; M0 probe done (results in `docs/m0-findings.md`). Date: 2026-12-19.*
*Working name `surge-seq` is a placeholder.*

## 1. What it is

A YAML-driven live music engine with an Ableton Live–style organisation (Tracks, Clips, Scenes in a Session grid, plus an Arrangement timeline projecting the same tracks). Patterns are written in a Go-native subset of the Strudel mini-notation and drive several **Surge XT** synthesizer instances running as in-process CLAP plugins inside a dedicated audio host.

The user edits one `arrangement.yaml` in Neovim. The daemon notices every save, parses, validates and applies it at the next musical boundary without interrupting playback. The UI is a **read-only monitor**: Session grid, Arrangement timeline, and which patterns are sounding right now (Strudel-style highlighting). Playback also runs fully headless.

## 2. Locked decisions

| Topic | Decision |
|---|---|
| Control plane | **Go** — user's preferred language: YAML compiler, pattern engine, session/arrangement state, clock, `ctl` CLI, TUI, control-socket server. Go is **the application**; it holds all musical logic and user-facing behaviour |
| Audio host | **Rust** (`clack-host`), an **appliance under the Go application**, kept small and stable behind a versioned protocol: CLAP loading, frame-stamped event dispatch, mixer, limiter, audio output. No YAML, pattern, scene, alias or scheduling-policy knowledge lives here |
| Surge hosting | One **Surge XT CLAP instance per track** (`/usr/lib/clap/Surge XT.clap`), patch loaded as CLAP plugin state, using the main `Output` port. Surge XT's internal Scene A/B stay a **patch-internal** matter, controlled by the patch's `Scene Mode` and `Active Scene` parameters (automation-capable like any other parameter); we do not route separate tracks into one instance via MIDI channels or use the per-scene `Scene A`/`Scene B` output ports as track buses (see "Surge XT scenes are not surge-seq scenes") |
| Timing | Go owns musical time; the Rust host owns the sample clock. Events are sent stamped with absolute sample frames 50–100 ms ahead. The host processes CLAP instances in fixed 32-aligned blocks (never splitting a plugin `process()` call at arbitrary event frames); Surge XT quantises events to its internal 32-sample block (`floor(frame/32)*32`, up to 31 samples early at 48 kHz). Host blocks must be multiples of 32 (see `docs/m0-findings.md`) |
| Transports | **No OSC at runtime.** No `surge-xt-cli`, no `pw-link` wiring, no PipeWire `filter-chain`, no launcher script |
| UI | **Neovim plugin (Lua)** as primary UI over a JSON state stream; **Go TUI** (Bubble Tea) built early as the maintainable first client and fallback; optional browser monitor much later. No Wails, no Svelte/TypeScript, no JavaScript runtime anywhere in the product |
| Pattern language | **Go-native subset of Strudel**, extended later by adding Go combinators — never by embedding JS. Called "Strudel-compatible subset" with deviations documented |
| YAML | Single source of truth / project file. Clip pool + Session placements + Arrangement placements. Valid changes apply at the next cycle boundary; invalid saves change nothing |
| Platform | Linux + PipeWire. Audio host via JACK (PipeWire's JACK layer), `cpal` as fallback |
| First usable version | Session View + read-only Arrangement timeline. Arrangement clip editing, session→arrangement capture, tempo automation, time signatures are later |
| Mixing | Inside the Rust host: per-track gain/pan/mute, master gain, built-in lookahead limiter (later). Surge XT Effects CLAP optional later |

## 3. Architecture

```
┌────────────────────────────── surge-seq (Go daemon, headless) ─────────────────────────────┐
│  YAML compiler/validator (source spans)   pattern engine (pure Query → events + spans)      │
│  musical clock / cycle state              scene + arrangement state machine, source rule    │
│  fsnotify directory watcher, debounce     event scheduler → sample-stamped events           │
│  Unix socket server (NDJSON)   ·   ctl CLI   ·   Go TUI client                              │
└───────────────┬──────────────────────────────────────────────▲──────────────────────────────┘
                │ Unix socket, newline-delimited JSON           │ clock_info, param_list, errors,
                │ configure / load_state / schedule / set_mixer │ late_event, xrun, state stream
                ▼                                               │
┌────────────────────────────── surge-seq-host (Rust, audio) ──┴──────────────────────────────┐
│  clack-host: N × Surge XT CLAP instances, opaque patch state bytes via CLAP state           │
│  lock-free queue → audio callback: 32-aligned blocks, frame-stamped events → render →       │
│  gain/pan/mute → master gain → limiter → JACK/PipeWire out. Sample counter = timing truth   │
└─────────────────────────────────────────────────────────────────────────────────────────────┘

Neovim plugin (Lua) ── reads the JSON state stream over the socket / `ctl watch --format json`
```

### Why this shape

The original Gemini design assumed Surge XT would execute timestamped OSC bundles at a future time. Surge XT ignores OSC bundle timetags (it processes each element immediately on receipt and applies it in the next audio callback), `/mnote` has no channel argument, and several OSC parameter paths and CLI flags were wrong. Moving Surge in-process as a CLAP plugin removes OSC, path guessing, per-instance process management and PipeWire plumbing, and gives frame-stamped note and parameter events (Surge resolves them to its 32-sample grid) plus in-host mixing.

**Go is the application; Rust is an appliance.** Everything that makes surge-seq *surge-seq* — YAML compilation and validation, the pattern engine, Session/Arrangement state, musical time and quantisation, scheduling policy, the control protocol's semantics, CLI/TUI — lives in Go. The Rust host (`surge-seq-host`) is a deliberately small, static, mostly-mechanical audio appliance behind a versioned protocol: it hosts CLAP plugin instances, owns the sample counter, turns scheduled note/parameter events into audio, mixes and outputs it, and reports factual events back (`clock_info`, `late_event`, `xrun`, `param_list`). It does not know what a clip, scene, cycle, pattern, alias or YAML file is, and its state is reconstructible from Go (`configure` + schedule). It can be kept simple enough to read in one sitting, replaced or restarted without touching the Go application, and its protocol evolves in versions rather than by leaking musical concepts into it.

### Surge XT scenes are not surge-seq scenes

Two unrelated things share the word "scene":

- **surge-seq scenes** are the Ableton Live–style rows in `arrangement.yaml` (`intro`, `build`, `drop`, …) that launch clips across tracks. They are Go state and know nothing about Surge's internals.
- **Surge XT Scene A / Scene B** are two complete sound layers inside a single Surge patch (each with its own oscillators, filters, envelopes, FX, LFOs). They are controlled by two ordinary CLAP parameters of the instance:
  - `Active Scene` (canonical key `active/scene`, CLAP id `1746267673`): `0` → Scene A, `1` → Scene B.
  - `Scene Mode` (canonical key `scene/mode`, CLAP id `1730096175`): `Single` (only the active scene plays), `Key Split` (keyboard split, see Split Point), `Dual` (both scenes layered), `Channel Split` (MIDI channel picks the scene).

What this means in practice:

- Each track's Surge instance plays whatever its loaded patch specifies. A patch in `Single` mode with `Active Scene = A` sounds only Scene A (this is the init default, and 601 of 637 factory patches are `Single`; 31 are `Dual`, 5 `Key Split`, 0 `Channel Split`). A patch can equally be `Single` with Scene B active (a few factory patches are), or `Dual`/`Key Split` where both scenes sound as designed.
- We are **not locked to Scene A**. You can load a patch that uses Scene B, edit the patch's scene settings, or send frame-stamped parameter changes to `active/scene` / `scene/mode` through aliases or patterns exactly like any other parameter (subject to Surge's 32-sample event grid). That switches/combines the sound layers of that track's patch; it is timbre behaviour, not track routing.
- "No Scene A/B channel routing" means we do not use one Surge instance as two tracks: no MIDI-channel multiplexing into Scene A/B, no per-scene `Scene A`/`Scene B` CLAP output ports as track buses, no engine-level dependency on `Channel Split`. Each track is its own instance on the main `Output`; the per-scene output ports are not used.

### Timing model

- Host sample counter (frames since stream start) is the single time base.
- Go maps its cycle clock to absolute frames using `clock_info` (frame + timestamp), sends events ahead of time, and re-syncs periodically to absorb clock drift.
- The host processes each CLAP instance in fixed blocks whose size is a multiple of 32 frames (e.g. 128/256/512), starting at frame 0, and passes that block's events timestamped relative to its start. It does **not** split a plugin `process()` call at arbitrary event frames: Surge's internal `blockPos` persists across calls, so starting a call mid-quantum would push events to the next 32-frame boundary (late instead of the enclosing grid point). Host-owned mixing (gain/pan/mute/limiter) may still act per sample.
- Surge XT drains its CLAP input events only at internal 32-sample block starts (`SURGE_COMPILE_BLOCK_SIZE=32`), so an event stamped for frame F takes effect at `floor(F/32)*32` — deterministic, up to 31 samples early (0.65 ms at 48 kHz). Host blocks must stay on 32-frame boundaries; non-multiple block sizes shift events up to 31 samples later. M1 settles the grid policy: accept the floor grid, pre-quantise stamps to nearest grid or never-early (`ceil`), or align generated events to the grid.
- Go's scheduling jitter is absorbed by the lookahead window (50–100 ms); the audio callback never locks or allocates. An event is late (`late_event`) if it reaches the host after the host has started the 32-aligned block containing its effective frame, so Go can widen its lead if needed.

### Cycles and cycle boundaries

A **cycle** is Strudel's unit of pattern time (not a scene and not a clip's own loop length). The transport's musical position is a continuous real number of cycles that starts at 0 when playback begins and increases forever; it never resets on edits or scene changes.

- A pattern is a pure function `Query(cycleStart, cycleEnd) → []Event` evaluated over unit intervals `[n, n+1)`. `note("c e g b")` places four events in every cycle; `<a b c d>` selects one per cycle; `*4` subdivides within a cycle.
- **Cycle boundaries** are the instants where the cycle position is an integer: 1.0, 2.0, 3.0, … (the start of cycle N). They are the grid on which scene launches (`quantize`), hot reload, clip removal and patch changes take effect.
- **Conversion to frames:** with `cps` cycles per second, a cycle lasts `1/cps` seconds or `sampleRate/cps` frames; the boundary of cycle N is at `originFrame + N * sampleRate / cps`, computed from the absolute cycle number so rounding never accumulates. Example: `cps: 0.5625` (135 BPM when one cycle = 4 beats) is 1.7778 s ≈ 85,333.33 frames per cycle at 48 kHz.
- **“Applied at the next cycle boundary”:** a valid save or queued launch made during cycle 17 (say at 17.62) leaves the old session sounding through the end of cycle 17 and switches at 18.0. The cycle counter/phase continues; unedited tracks are not restarted, new patterns are evaluated from the boundary onward, and events at/after the boundary are scheduled ahead as frame-stamped events.
- **Quantize:** `none` = immediately; `1/4` = next quarter-cycle boundary (one beat in the 4/4 convention); `1 cycle` = next integer cycle (default for YAML hot reload, which always uses the global 1-cycle boundary regardless of a clip's `cycles:` length); `4 cycles` = next multiple of 4 cycles.
- Follow actions and arrangement positions count in these same cycles (`follow: { after: 8 }` = 8 cycles after entering the scene; arrangement `loop: [0, 64]` = cycles 0–64).
- The boundary is frame-exact in Go's schedule, but events dispatched to Surge XT still resolve to Surge's 32-sample grid (`floor(frame/32)*32`), so an audible switch on a Surge track can be up to 31 samples early.

### Control protocol (v1 sketch)

Unix domain socket, newline-delimited JSON, versioned.

- Go → host: `configure(tracks, patch_state_bytes, gain/pan/mute)`, `load_state(track, bytes)` (cycle-boundary patch change), `schedule([{frame, track, kind: note_on | note_off | param, id, value, ...}])`, `set_mixer(...)`, `clock_info()`. Go's patch loader reads project-relative patch files and decodes them (`Surge .fxp` → length-prefixed `sub3` blob, or raw `sub3`/XML) before sending opaque state bytes; the host only calls CLAP `state.load`.
- Host → Go: `started`, `param_list` (raw CLAP parameter facts: id, name, module, flags, current value, display text; Go derives canonical keys and validates aliases), `late_event`, `xrun`, `error`, `clock_info`.
- Control thread → audio thread through a lock-free ring buffer. Patch state loads run from the control thread (Surge enqueues them internally and applies them on its audio thread at the next internal block).
- The daemon's client-facing stream (consumed by TUI and Neovim plugin): active scene, per-track active clip, cycle/beat, arrangement playhead, sounding-event source spans, buffer revision hash, errors with YAML line/column.

## 4. YAML (v1 sketch)

```yaml
version: 1

session:
  cps: 0.5625            # 135 BPM (4/4)
  quantize: 1 cycle      # launches take effect on: none | 1/4 | 1 cycle | 4 cycles
  autoplay: true         # start the clock as soon as the file loads
  start: intro           # scene entered on load; defaults to first scene

tracks:
  drums:
    instrument: surge
    patch: patches/909-kit        # .fxp, project-relative
    gain: 0.9
    pan: 0.0
    aliases:
      cutoff: filter/1/cutoff     # resolved to a real CLAP param of the loaded patch
  bass:
    instrument: surge
    patch: patches/acid-bass
    gain: 0.8
    aliases:
      cutoff: filter/1/cutoff
      drive: waveshaper/drive

clips:
  kick:
    track: drums
    cycles: 1
    legato: 0.5
    pattern: 'note("c1*4").vel("115 95 105 95")'
  acid:
    track: bass
    cycles: 4
    legato: 0.8
    pattern: |
      note("<f1 f1 g#1 c2>*4").scale("F:minor")
        .cutoff("0.2 0.7 0.3 0.9").drive("0.3 0.8")

scenes:
  intro:
    key: "1"
    clips: { drums: [kick] }
    follow: { after: 8, next: build }     # 8 cycles, then scene "build"
  build:
    key: "2"
    clips: { drums: [kick, perc] }
    follow: { after: 8, next: drop }
  drop:
    key: "3"
    clips: { drums: [kick, perc], bass: [acid] }
    follow: { after: 16, next: self }     # self = repeat this scene
  outro:
    key: "4"
    clips: { drums: [kick] }
    follow: { after: 8, next: stop }      # stop the transport
```

```yaml
arrangement:            # optional, later milestone (read-only timeline first)
  loop: [0, 64]         # loop region in cycles
  clips:
    - { clip: kick, start: 0,  length: 64 }
    - { clip: acid, start: 16, length: 32 }
```

### YAML semantics

- **Clip pool vs placements.** Clips hold content only (track, pattern, cycles, legato). Session places them in scene slots; Arrangement places them at timeline positions. Same clips, same tracks, same synth — different placement data.
- **Source rule (from day one).** Each track plays either its Session clip or its Arrangement content at any moment; launching a Session clip takes the track over; "back to arrangement" returns it. Both compile to the same sample-stamped events, so the Rust host is unaware of the difference.
- **Follow actions** are scene-level: `after` counts cycles from entering the scene; `next` is another scene name, `self`, or `stop`. A scene without `follow` stays until replaced. No reserved scene names (`loop` is a legal scene name; looping is `self`).
- **Keys.** `key: "1"`…`"9"` binds a scene; omitted keys are assigned 1–9 in listed order. Launch is queued to the next `quantize` boundary and resets the follow counter. Space = play/stop, `Esc` = all notes off.
- **Aliases** resolve against a canonical key catalog. All 775 Surge XT parameters exist with the same names and CLAP IDs regardless of the loaded patch (only values change), so Go embeds a static key → CLAP-ID catalog generated from the M0 probe (`m0-probe params --json`) for offline validation (`--validate`), and cross-checks it against the host's live raw `param_list` for version mismatches. Canonical keys are display-name slugs derived from the CLAP name + module, collision-free over all 775 Surge XT 1.3.4 parameters: `filter/1/cutoff`, `waveshaper/drive`, `volume`, `global/volume`, B-scene params prefixed with `b/` (`docs/m0-findings.md` §5). Go owns key derivation and alias resolution; the wire protocol uses numeric CLAP parameter IDs. Parameter values are normalised `0..1` (Surge's CLAP `default_value` is unreliable, so initial/current values come from `get_value`); human-readable units come from CLAP `value_to_text` for display only. Surge's internal scene controls are reachable the same way: `active/scene` and `scene/mode` are ordinary parameters (see "Surge XT scenes are not surge-seq scenes").
- **Arrangement playback** starts only in arrangement mode (switch to be defined when Arrangement playback is built); the first version shows it read-only.

### Hot reload semantics (Neovim workflow)

- Watch the **parent directory** of the target file (Neovim saves via temp-file + rename), filter by filename, ignore `.swp`, `~` backups, `4913` probes.
- Debounce ~100–200 ms, then read + compile the whole file.
- `autoplay`, `start`, `key` are read when the clock starts; editing them mid-set does not move the transport.
- Everything else (pattern text, clips, scenes, follow targets, aliases, patch, gain/pan) is recompiled on save and applied at the **next cycle boundary**. The musical clock and phase never reset.
- **Patch changes are destructive and boundary-only.** A changed `patch:` is decoded by Go and sent via `load_state` at the next cycle boundary, ordered before that cycle's notes. Surge applies an active-instance state load at its next internal block and calls `stopSound()`, cutting release tails and possibly retriggering held notes; it is not a sample-accurate stream event and is never applied mid-cycle. The exact ordering (state load vs. the first new note at the boundary) is verified in M1.
- Removed active clip → silent at the boundary; removed active scene → stops at the boundary.
- Invalid file (YAML error, unknown function, bad alias, unresolved clip, unreadable/invalid patch) → old session keeps playing, nothing changes, error with line/column shown in diagnostics/status and logged.
- `surge-seq --validate file.yaml` runs the same compiler without audio.

## 5. Pattern language (Strudel-compatible subset)

- A pattern is a pure function `Query(cycleStart, cycleEnd) → []Event`. Mini-notation constructs and Strudel functions are small Go combinators returning that type; extending the language = parser support + one combinator + tests. No JavaScript runtime, ever.
- **v1 scope** (final list in `docs/pattern-language.md`, first deliverable of the pattern milestone): mini-notation sequences, `[ ]` stacking/subdivision, `< >` alternation, `*` / `/` speed, `~` rests, `@` weights, `,` polyphony, `(k,n)` euclidean, `{ }%` polymeter; functions such as `note`, `scale`, `fast`, `slow`, `rev`, `every`, `struct`, `euclid`, `sometimes` / `rarely`, plus track-alias parameter methods (`.cutoff()`, `.vel()`, `.drive()` …) documented as extensions, not Strudel.
- Unknown constructs are validation errors, not silent no-ops.
- **Deterministic randomness:** `.sometimes()`, `.rarely()`, `.degradeBy()` hash `(pattern node, cycle, event index)` so results are stateless and stable across hot reloads and lookahead re-queries.
- **Source spans:** the parser records byte offsets for every node/leaf; each event carries the spans that produced it, mapped to file positions for UI highlighting.
- **Conformance vectors:** table-driven tests with expected event lists per construct and composite patterns. Golden vectors may be generated once at development time from real Strudel (Node is installed) and committed as plain JSON; nothing JavaScript ships or runs in the app.

## 6. UI

### Neovim plugin (primary)

- **In-buffer highlighting in `arrangement.yaml`:** active scene lines, active clip entries, and the spans of the active clip's `pattern:` that are sounding now (short notes flash, long notes stay lit).
- **Revision guard:** in-buffer highlights are shown only while the buffer is unmodified *and* its content hash equals the revision the daemon compiled. The first keystroke clears them (`nvim_buf_attach`), they return after a save + successful compile of that exact revision. Invalid save → cleared + red diagnostics (`vim.diagnostic.set`, line/column from the daemon).
- **Panels** (read-only floating/scratch buffers, independent of buffer edits): Now Playing (active clip per track, pattern with sounding-span highlights, cycle/beat bar), Session grid (active/queued cells, event flashes), Arrangement timeline (blocks + playhead, active placement).
- **Keymaps:** `1`–`9` launch scenes, Space play/stop, `Esc` panic; `:SurgeSeq` commands to open/close panels.
- Roughly 250–400 lines of Lua, no plugin-manager or framework dependency; consumes the same JSON stream as the TUI.

### Go TUI (early, maintainable, fallback)

- Bubble Tea + Lipgloss single screen: Session grid, now-playing with highlights, status line. Keys as above. Runs in a terminal split next to Neovim or inside `:terminal`; works over SSH. Deliberately minimal — no feature-parity obligation, no Arrangement editing.

### Optional later

- Browser/tablet monitor served by the daemon on localhost/LAN, server-rendered Go HTML + a small fixed vanilla-JS file. Optional; not planned now.

## 7. Milestones

| | Deliverable | Done when |
|---|---|---|
| **M0** ✅ done | Rust CLAP probe (offline) | Loads `/usr/lib/clap/Surge XT.clap`, enumerates parameters, loads a factory `.fxp` (patches in `/usr/share/surge-xt/patches_factory/`) via CLAP state, renders a note to WAV at 48 kHz, and a frame-stamped parameter change lands in the audio — without an audio device. Settles patch-state loading, parameter-event timing and the alias key format. Completed: `host/src/bin/probe.rs`, results in `docs/m0-findings.md` |
| **M1** | Audio host + protocol + timing test | Live JACK/PipeWire output, 1–4 Surge instances, Unix-socket control, raw `param_list`, patch state loading and live boundary ordering; loopback recording confirms onsets at requested frames under the agreed timing policy (including Surge's 32-sample grid); no xruns at 128 frames; late-event/xrun reporting |
| **M2** | Go core + TUI | YAML v1 compile/validate with spans (including embedded Surge parameter catalog for alias checks), pattern engine + conformance vectors, clock→frame mapping, quantized scene launch, follow actions, panic; fsnotify hot reload (debounced, directory watch, invalid-save retention); testable against a fake host; minimal TUI visible |
| **M3** | Neovim plugin | State stream consumed; in-buffer highlights with revision guard; Now Playing, Session and Arrangement panels; diagnostics; keymaps |
| **M4** | Rig polish | Host supervision/restart with state restore, built-in lookahead limiter, meters, setlist/folder loading, `--validate` CLI polish |
| later | Arrangement playback mode and editing, session→arrangement capture, tempo automation/time signatures, Ableton Link, recording/export, external OSC/MIDI control, extra CLAP instruments (Dexed, Stochas, Surge XT Effects are already installed) | — |

## 8. Environment (this machine)

- Go 1.27.5, Rust 1.98.1 / cargo, gcc, pkg-config
- Surge XT 1.3.4: `/usr/lib/clap/Surge XT.clap`, `/usr/lib/clap/Surge XT Effects.clap`, plus `Dexed.clap`, `Stochas.clap`; factory patches under `/usr/share/surge-xt/patches_factory/`
- PipeWire tools (`pw-link`, `pw-cli`, `pw-dump`, `pw-record`), `surge-xt-cli` 1.3 (not used by the app)
- Node is present (dev-time generation of conformance vectors only, if used)

## 9. Open items to settle during M0/M1/M2

Settled in M0 (details and repro in `docs/m0-findings.md`):
- Surge XT's CLAP state extension takes the raw `sub3` patch blob (or XML), not a `.fxp` wrapper. A factory `.fxp` is unwrapped by extracting the big-endian length-prefixed `sub3` payload; loading `Basses/Bass 1.fxp` verified.
- Frame-stamped events: note-on, note-off and parameter events are deterministic and land on `floor(frame/32)*32` (Surge's internal 32-sample block), up to 31 samples early. Host blocks must be multiples of 32. Also: the init patch has oscillator retrigger Off, so timing tests must set `A Osc 1 Retrigger=1` for deterministic phase.
- Alias key format: canonical display-name slug (collision-free on 1.3.4); numeric CLAP IDs on the wire.

Still open:
- M1 timing policy for Surge's 32-sample grid: accept, nearest-grid, or never-early.
- Live patch-change ordering at cycle boundaries (state load vs. boundary notes; Surge's `stopSound`/retrigger behaviour).
- Audio backend choice: JACK through PipeWire vs `cpal` (behind a small backend trait).
- Limiter: small built-in lookahead limiter vs hosting a CLAP limiter.
- CPU headroom with N instances at 128/256 frames on the target machine.
- Exact YAML field names freeze when the Go compiler types are written.
- Follow actions stay scene-level (as designed) or also per-clip like Ableton.
- Pattern v1 scope list and its conformance vectors.

## 10. Summary of corrections to the original Gemini design

- OSC bundle timetags are ignored by Surge XT → sample-accurate lookahead via NTP bundles does not work; replaced by in-process CLAP hosting with sample-stamped events.
- `/mnote` / `/mnote/rel` take `pitch, velocity, [noteID]` — no channel; the `channel: 0.0/1.0` Scene A/B routing was invalid; replaced by one instance per track.
- Parameter addresses (`/param/a_filter_1_cutoff`, `/param/global_volume`, …) did not match Surge's real spec (`/param/a/filter/1/cutoff`, `/param/global/volume`, …); Surge's OSC parameter ranges were not all 0–1 floats (CLAP exposes all 775 as normalised 0–1); `/patch/load_user` is for the user patch dir, factory patches need `/patch/load` or `--init-patch`. All OSC path handling is gone; aliases resolve against real CLAP parameters.
- `surge-xt-cli` launcher used wrong flags (`--audio-interface=JACK`, no `--osc-in-port`) and hand-written `SurgeXTConfig.xml`; no longer relevant.
- Datastar + gomponents in Wails was an impedance mismatch; Wails/Svelte/TS were later dropped entirely for a headless daemon + Neovim plugin + Go TUI.
- PipeWire `filter-chain` "zero added latency" claim was overstated; mixing now lives in the audio host.
- The transcript's code was never compiled or run; it is treated as a design sketch only.
