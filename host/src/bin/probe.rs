//! M0 probe: load Surge XT's CLAP bundle, inspect it, load a factory patch via CLAP
//! state, and render sample-stamped notes/parameter changes offline to a WAV file.
//!
//! Subcommands:
//!   descriptors   list plugins contained in a CLAP bundle
//!   info          instantiate a plugin, show its ports/extensions/parameter count
//!   params        list all CLAP parameters (optionally after loading a patch)
//!   render        offline-render a note + scheduled events to a WAV file
//!
//! Run `m0-probe <subcommand> --help` for flags.

use std::fs::File;
use std::io::{Cursor, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use clack_extensions::audio_ports::{AudioPortInfoBuffer, PluginAudioPorts};
use clack_extensions::latency::PluginLatency;
use clack_extensions::note_ports::{NotePortInfoBuffer, PluginNotePorts};
use clack_extensions::params::{ParamInfoBuffer, PluginParams};
use clack_extensions::state::PluginState;
use clack_host::events::event_types::{NoteOffEvent, NoteOnEvent, ParamValueEvent};
use clack_host::prelude::*;
use surge_seq_host::{SurgeSeqHost, instantiate, load_entry};

const DEFAULT_PLUGIN: &str = "/usr/lib/clap/Surge XT.clap";

fn main() -> Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() || argv[0] == "-h" || argv[0] == "--help" {
        print_usage();
        return Ok(());
    }

    let sub = argv[0].as_str();
    let opts = Opts::parse(&argv[1..])?;

    match sub {
        "descriptors" => cmd_descriptors(&opts),
        "info" => cmd_info(&opts),
        "params" => cmd_params(&opts),
        "render" => cmd_render(&opts),
        other => bail!("unknown subcommand {other:?} (try --help)"),
    }
}

fn print_usage() {
    eprintln!(
        "\
usage: m0-probe <subcommand> [options]

subcommands:
  descriptors     list plugins in a CLAP bundle
  info            show plugin ports, extensions, latency and parameter count
  params          list CLAP parameters (id, name, module, min/max/default, current value)
  render          offline-render a note + scheduled events to WAV

common options:
  --plugin PATH   CLAP bundle (default: {DEFAULT_PLUGIN})
  --id ID         plugin id inside the bundle (default: first plugin)
  --patch FILE    load a factory .fxp (or a raw Surge `sub3` / XML patch) via CLAP state
  --logs          print plugin log messages to stderr

render options:
  --out FILE      output WAV (required)
  --sr N          sample rate (default 48000)
  --block N       process block size in frames (default 512)
  --seconds N     render length in seconds (default 2.0)
  --note MIDI     MIDI note key to play (default 60); omit note events with --silent
  --vel V         note velocity 0..1 (default 0.8)
  --note-at FRAME frame of note-on (default 0)
  --note-len N    note duration in frames (default: half of --seconds)
  --param SPEC    sample-stamped parameter change: ID=VALUE@FRAME (repeatable;
                  @FRAME defaults to 0)
  --silent        don't schedule any note events

params options:
  --json FILE     also write the parameter list as JSON
  --filter TEXT   only show parameters whose id/name/module contains TEXT
"
    );
}

#[derive(Default, Clone)]
struct Opts {
    plugin: Option<String>,
    id: Option<String>,
    patch: Option<String>,
    json: Option<String>,
    out: Option<String>,
    seconds: Option<f64>,
    sr: Option<u32>,
    block: Option<u32>,
    note: Option<u16>,
    vel: Option<f64>,
    note_at: Option<u64>,
    note_len: Option<u64>,
    params: Vec<String>,
    filter: Option<String>,
    silent: bool,
    logs: bool,
}

impl Opts {
    fn parse(args: &[String]) -> Result<Self> {
        let mut o = Opts::default();
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if arg == "-h" || arg == "--help" {
                print_usage();
                std::process::exit(0);
            }
            let (key, inline) = match arg.split_once('=') {
                Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
                _ => (arg.as_str(), None),
            };
            let mut take = |name: &str| -> Result<String> {
                if let Some(v) = inline.clone() {
                    Ok(v)
                } else {
                    i += 1;
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| anyhow!("missing value for {name}"))
                }
            };
            match key {
                "--plugin" => o.plugin = Some(take(key)?),
                "--id" => o.id = Some(take(key)?),
                "--patch" => o.patch = Some(take(key)?),
                "--json" => o.json = Some(take(key)?),
                "--out" => o.out = Some(take(key)?),
                "--seconds" => o.seconds = Some(take(key)?.parse()?),
                "--sr" => o.sr = Some(take(key)?.parse()?),
                "--block" => o.block = Some(take(key)?.parse()?),
                "--note" => o.note = Some(take(key)?.parse()?),
                "--vel" => o.vel = Some(take(key)?.parse()?),
                "--note-at" => o.note_at = Some(take(key)?.parse()?),
                "--note-len" => o.note_len = Some(take(key)?.parse()?),
                "--param" => o.params.push(take(key)?),
                "--filter" => o.filter = Some(take(key)?),
                "--silent" => o.silent = true,
                "--logs" => o.logs = true,
                other => bail!("unknown option {other:?} (try --help)"),
            }
            i += 1;
        }
        Ok(o)
    }

    fn plugin_path(&self) -> String {
        self.plugin
            .clone()
            .unwrap_or_else(|| DEFAULT_PLUGIN.to_string())
    }
}

struct PortDesc {
    index: u32,
    name: String,
    channels: u32,
    is_main: bool,
}

fn output_ports(plugin: &mut PluginInstance<SurgeSeqHost>) -> Result<Vec<PortDesc>> {
    let ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginAudioPorts>()
        .ok_or_else(|| anyhow!("plugin has no audio-ports extension"))?;
    let handle = plugin.plugin_handle();
    let count = ext.count(&handle, false);
    let mut buf = AudioPortInfoBuffer::new();
    let mut out = Vec::new();
    for idx in 0..count {
        let info = ext
            .get(&handle, idx, false, &mut buf)
            .ok_or_else(|| anyhow!("audio port {idx} missing"))?;
        out.push(PortDesc {
            index: idx,
            name: String::from_utf8_lossy(info.name).into_owned(),
            channels: info.channel_count,
            is_main: info.flags.contains(clack_extensions::audio_ports::AudioPortFlags::IS_MAIN),
        });
    }
    Ok(out)
}

fn input_port_count(plugin: &mut PluginInstance<SurgeSeqHost>) -> Result<Vec<u32>> {
    let ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginAudioPorts>()
        .ok_or_else(|| anyhow!("plugin has no audio-ports extension"))?;
    let handle = plugin.plugin_handle();
    let count = ext.count(&handle, true);
    let mut buf = AudioPortInfoBuffer::new();
    let mut out = Vec::new();
    for idx in 0..count {
        let info = ext
            .get(&handle, idx, true, &mut buf)
            .ok_or_else(|| anyhow!("audio input port {idx} missing"))?;
        out.push(info.channel_count);
    }
    Ok(out)
}

/// Surge XT's CLAP state is the raw `sub3` patch blob (`SurgePatch::save_patch`),
/// not a JUCE `.fxp` file. A `.fxp` wraps that blob in an FXP chunk: a big-endian
/// 32-bit length followed by the bytes starting with the `sub3` tag. Plain XML
/// patches are accepted by `load_patch` too and passed through unchanged.
fn surge_patch_payload(bytes: &[u8]) -> Result<&[u8]> {
    if bytes.starts_with(b"sub3") {
        return Ok(bytes);
    }
    if bytes.starts_with(b"CcnK") {
        if let Some(pos) = bytes.windows(4).position(|w| w == b"sub3") {
            if pos >= 4 {
                let size = u32::from_be_bytes(bytes[pos - 4..pos].try_into().unwrap()) as usize;
                let end = pos
                    .checked_add(size)
                    .ok_or_else(|| anyhow!("FXP chunk size overflow"))?;
                if end <= bytes.len() {
                    return Ok(&bytes[pos..end]);
                }
            }
        }
        bail!("FXP file does not contain a valid Surge patch chunk (no complete `sub3` payload)");
    }
    if bytes.starts_with(b"<?xml") || bytes.windows(6).any(|w| w == b"<patch") {
        return Ok(bytes);
    }
    bail!("unrecognized patch format (expected Surge `.fxp` or XML patch)");
}

fn load_patch(plugin: &mut PluginInstance<SurgeSeqHost>, path: &Path) -> Result<()> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading patch {}", path.display()))?;
    let payload = surge_patch_payload(&bytes)
        .with_context(|| format!("reading patch {}", path.display()))?;
    let state_ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginState>()
        .ok_or_else(|| anyhow!("plugin has no state extension"))?;
    let mut cursor = Cursor::new(payload);
    state_ext
        .load(&mut plugin.plugin_handle(), &mut cursor)
        .map_err(|e| anyhow!("CLAP state load failed for {}: {e}", path.display()))?;
    eprintln!(
        "[probe] patch payload: {} bytes (input file {} bytes)",
        payload.len(),
        bytes.len()
    );
    Ok(())
}

fn open_instance(opts: &Opts) -> Result<PluginInstance<SurgeSeqHost>> {
    let path = opts.plugin_path();
    let entry = load_entry(&path).with_context(|| format!("loading CLAP bundle {path}"))?;
    let (mut plugin, id) = instantiate(&entry, opts.id.as_deref(), opts.logs)?;
    eprintln!("[probe] loaded {id} from {path}");
    if let Some(patch) = &opts.patch {
        load_patch(&mut plugin, Path::new(patch))?;
        eprintln!("[probe] loaded patch state from {patch}");
    }
    Ok(plugin)
}

fn cmd_descriptors(opts: &Opts) -> Result<()> {
    let path = opts.plugin_path();
    let entry = load_entry(&path).with_context(|| format!("loading CLAP bundle {path}"))?;
    let factory = entry
        .get_plugin_factory()
        .ok_or_else(|| anyhow!("bundle has no plugin factory"))?;
    for d in factory.plugin_descriptors() {
        println!(
            "id={} name={} vendor={} version={}",
            d.id().map(|s| s.to_string_lossy()).unwrap_or_default(),
            d.name().map(|s| s.to_string_lossy()).unwrap_or_default(),
            d.vendor().map(|s| s.to_string_lossy()).unwrap_or_default(),
            d.version().map(|s| s.to_string_lossy()).unwrap_or_default(),
        );
    }
    Ok(())
}

fn cmd_info(opts: &Opts) -> Result<()> {
    let mut plugin = open_instance(opts)?;

    let out_ports = output_ports(&mut plugin)?;
    let in_ports = input_port_count(&mut plugin)?;
    println!("audio input ports:  {in_ports:?} (channels per port)");
    println!("audio output ports: {} total", out_ports.len());
    for p in &out_ports {
        println!(
            "  #{} name={:?} channels={} main={}",
            p.index, p.name, p.channels, p.is_main
        );
    }

    let note_ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginNotePorts>();
    if let Some(ext) = note_ext {
        let handle = plugin.plugin_handle();
        for (is_input, label) in [(true, "input"), (false, "output")] {
            let count = ext.count(&handle, is_input);
            let mut buf = NotePortInfoBuffer::new();
            for idx in 0..count {
                if let Some(info) = ext.get(&handle, idx, is_input, &mut buf) {
                    println!(
                        "note {label} port #{idx}: name={:?} dialects={:?} preferred={:?}",
                        String::from_utf8_lossy(info.name),
                        info.supported_dialects,
                        info.preferred_dialect
                    );
                }
            }
        }
    } else {
        println!("note ports: extension not present");
    }

    let params_ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginParams>()
        .ok_or_else(|| anyhow!("plugin has no params extension"))?;
    let param_count = {
        let handle = plugin.plugin_handle();
        params_ext.count(&handle)
    };
    println!("params: {param_count}");

    let latency_ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginLatency>();
    match latency_ext {
        Some(ext) => {
            let handle = plugin.plugin_handle();
            println!("latency: {} samples", ext.get(&handle));
        }
        None => println!("latency: extension not present"),
    }

    let state_ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginState>();
    println!("state extension: {}", state_ext.is_some());
    Ok(())
}

struct ParamRow {
    index: u32,
    id: u32,
    name: String,
    module: String,
    min: f64,
    max: f64,
    default: f64,
    flags: String,
    value: f64,
    text: String,
}

fn read_params(plugin: &mut PluginInstance<SurgeSeqHost>) -> Result<Vec<ParamRow>> {
    let params_ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginParams>()
        .ok_or_else(|| anyhow!("plugin has no params extension"))?;
    let handle = plugin.plugin_handle();
    let count = params_ext.count(&handle);
    let mut buf = ParamInfoBuffer::new();
    let mut text_buf = [0u8; 256];
    let mut rows = Vec::with_capacity(count as usize);

    for idx in 0..count {
        let Some(info) = params_ext.get_info(&handle, idx, &mut buf) else {
            continue;
        };
        let id_raw = info.id.get();
        let value = params_ext.get_value(&handle, info.id).unwrap_or(f64::NAN);
        let text = match params_ext.value_to_text(&handle, info.id, value, &mut text_buf) {
            Ok(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            Err(_) => String::new(),
        };
        rows.push(ParamRow {
            index: idx,
            id: id_raw,
            name: String::from_utf8_lossy(info.name).into_owned(),
            module: String::from_utf8_lossy(info.module).into_owned(),
            min: info.min_value,
            max: info.max_value,
            default: info.default_value,
            flags: format!("{:?}", info.flags),
            value,
            text,
        });
    }
    Ok(rows)
}

fn cmd_params(opts: &Opts) -> Result<()> {
    let mut plugin = open_instance(opts)?;
    let rows = read_params(&mut plugin)?;

    let filter = opts.filter.as_deref().map(|s| s.to_lowercase());
    let mut shown = 0usize;
    for r in &rows {
        if let Some(f) = &filter {
            let hay = format!("{} {} {}", r.id, r.name, r.module).to_lowercase();
            if !hay.contains(f) {
                continue;
            }
        }
        shown += 1;
        println!(
            "{:4} id={:<8} value={:<12} text={:<16} min={:<10} max={:<10} default={:<10} name={:?} module={:?} flags={}",
            r.index,
            r.id,
            format!("{:.5}", r.value),
            format!("{:?}", r.text),
            r.min,
            r.max,
            r.default,
            r.name,
            r.module,
            r.flags
        );
    }
    eprintln!("[probe] {} parameters total, {shown} shown", rows.len());

    if let Some(json_path) = &opts.json {
        use serde::Serialize;
        #[derive(Serialize)]
        struct Out<'a> {
            index: u32,
            id: u32,
            name: &'a str,
            module: &'a str,
            min: f64,
            max: f64,
            default: f64,
            value: f64,
            text: &'a str,
            flags: &'a str,
        }
        let out: Vec<Out> = rows
            .iter()
            .map(|r| Out {
                index: r.index,
                id: r.id,
                name: &r.name,
                module: &r.module,
                min: r.min,
                max: r.max,
                default: r.default,
                value: r.value,
                text: &r.text,
                flags: &r.flags,
            })
            .collect();
        let mut f = File::create(json_path)?;
        serde_json::to_writer_pretty(&mut f, &out)?;
        writeln!(f)?;
        eprintln!("[probe] wrote {json_path}");
    }
    Ok(())
}

#[derive(Clone)]
enum Scheduled {
    NoteOn { frame: u64, key: u16, vel: f64 },
    NoteOff { frame: u64, key: u16 },
    Param { frame: u64, id: ClapId, value: f64 },
}

impl Scheduled {
    fn frame(&self) -> u64 {
        match self {
            Scheduled::NoteOn { frame, .. }
            | Scheduled::NoteOff { frame, .. }
            | Scheduled::Param { frame, .. } => *frame,
        }
    }
}

fn cmd_render(opts: &Opts) -> Result<()> {
    let out_path = opts
        .out
        .clone()
        .ok_or_else(|| anyhow!("--out FILE is required"))?;
    let sr = opts.sr.unwrap_or(48_000);
    let block = opts.block.unwrap_or(512);
    let seconds = opts.seconds.unwrap_or(2.0);
    let total_frames = (seconds * sr as f64).round() as u64;

    let mut plugin = open_instance(opts)?;

    // Parameter list is needed to resolve IDs and to report values after patch load.
    let params_ext = plugin
        .plugin_shared_handle()
        .get_extension::<PluginParams>()
        .ok_or_else(|| anyhow!("plugin has no params extension"))?;

    let out_ports = output_ports(&mut plugin)?;
    if out_ports.is_empty() {
        bail!("plugin has no audio output ports");
    }
    let in_ports = input_port_count(&mut plugin)?;
    let main_port_index = out_ports
        .iter()
        .position(|p| p.is_main)
        .unwrap_or(0);

    let latency = plugin
        .plugin_shared_handle()
        .get_extension::<PluginLatency>()
        .map(|ext| {
            let handle = plugin.plugin_handle();
            ext.get(&handle)
        })
        .unwrap_or(0);

    // Build the event schedule.
    let note = opts.note.unwrap_or(60);
    let vel = opts.vel.unwrap_or(0.8);
    let note_at = opts.note_at.unwrap_or(0);
    let note_len = opts.note_len.unwrap_or(total_frames / 2);

    let mut schedule: Vec<Scheduled> = Vec::new();
    if !opts.silent {
        if note_at < total_frames {
            schedule.push(Scheduled::NoteOn {
                frame: note_at,
                key: note,
                vel,
            });
        }
        if note_at + note_len < total_frames {
            schedule.push(Scheduled::NoteOff {
                frame: note_at + note_len,
                key: note,
            });
        }
    }

    let mut param_events_for_report: Vec<(ClapId, f64, u64)> = Vec::new();
    for spec in &opts.params {
        let (lhs, rhs) = spec
            .split_once('=')
            .ok_or_else(|| anyhow!("bad --param {spec:?}: expected ID=VALUE[@FRAME]"))?;
        let id_raw: u32 = lhs
            .trim()
            .parse()
            .with_context(|| format!("bad parameter id in {spec:?}"))?;
        let (val_str, frame_str) = match rhs.split_once('@') {
            Some((v, f)) => (v, Some(f)),
            None => (rhs, None),
        };
        let value: f64 = val_str
            .parse()
            .with_context(|| format!("bad parameter value in {spec:?}"))?;
        let frame: u64 = match frame_str {
            Some(f) => f.parse().with_context(|| format!("bad frame in {spec:?}"))?,
            None => note_at,
        };
        let id = ClapId::from_raw(id_raw)
            .ok_or_else(|| anyhow!("invalid CLAP parameter id {id_raw}"))?;
        schedule.push(Scheduled::Param { frame, id, value });
        param_events_for_report.push((id, value, frame));
    }
    schedule.sort_by_key(|e| e.frame());

    // Allocate buffers.
    let audio_config = PluginAudioConfiguration {
        sample_rate: sr as f64,
        min_frames_count: block,
        max_frames_count: block,
    };
    let audio_processor = plugin.activate(|_, _| (), audio_config)?;
    let mut started = audio_processor
        .start_processing()
        .map_err(|e| anyhow!("start_processing failed: {e}"))?;

    let mut input_audio: Vec<Vec<Vec<f32>>> = in_ports
        .iter()
        .map(|&ch| vec![vec![0.0f32; block as usize]; ch as usize])
        .collect();
    let mut output_audio: Vec<Vec<Vec<f32>>> = out_ports
        .iter()
        .map(|p| vec![vec![0.0f32; block as usize]; p.channels as usize])
        .collect();

    let in_channels: usize = in_ports.iter().map(|&c| c as usize).sum();
    let out_channels: usize = out_ports.iter().map(|p| p.channels as usize).sum();

    // WAV output: stereo, float32. Take the main output port (mono duplicated to stereo).
    let main_channels = out_ports[main_port_index].channels as usize;
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut wav = hound::WavWriter::create(&out_path, spec)
        .with_context(|| format!("creating WAV {out_path}"))?;

    let mut first_nonzero: Option<u64> = None;
    let mut peak = 0.0f32;
    let mut next_event = 0usize;
    let mut events_buf = EventBuffer::with_capacity(32);

    let mut block_start: u64 = 0;
    let mut written: u64 = 0;
    while block_start < total_frames {
        for port in &mut output_audio {
            for ch in port {
                ch.fill(0.0);
            }
        }

        events_buf.clear();
        while next_event < schedule.len() && schedule[next_event].frame() < block_start + block as u64
        {
            let e = &schedule[next_event];
            let time = (e.frame() - block_start) as u32;
            match e {
                Scheduled::NoteOn { key, vel, .. } => {
                    let pckn = Pckn::new(0u16, 0u16, *key, 1u32);
                    events_buf.push(&NoteOnEvent::new(time, pckn, *vel));
                }
                Scheduled::NoteOff { key, .. } => {
                    let pckn = Pckn::new(0u16, 0u16, *key, 1u32);
                    events_buf.push(&NoteOffEvent::new(time, pckn, 0.0));
                }
                Scheduled::Param { id, value, .. } => {
                    events_buf.push(&ParamValueEvent::new(time, *id, Pckn::match_all(), *value));
                }
            }
            next_event += 1;
        }
        events_buf.sort();

        let mut out_events_buf = EventBuffer::with_capacity(16);
        let input_events = events_buf.as_input();
        let mut output_events = out_events_buf.as_output();

        let mut in_audio_ports = AudioPorts::with_capacity(in_channels, input_audio.len());
        let mut out_audio_ports = AudioPorts::with_capacity(out_channels, output_audio.len());

        let status = {
            let input_wrappers = in_audio_ports.with_input_buffers(input_audio.iter_mut().map(|p| {
                AudioPortBuffer {
                    latency: 0,
                    channels: AudioPortBufferType::f32_input_only(
                        p.iter_mut().map(|ch| InputChannel::constant(ch)),
                    ),
                }
            }));
            let mut output_wrappers = out_audio_ports.with_output_buffers(
                output_audio.iter_mut().map(|p| AudioPortBuffer {
                    latency: 0,
                    channels: AudioPortBufferType::f32_output_only(
                        p.iter_mut().map(|ch| ch.as_mut_slice()),
                    ),
                }),
            );
            started.process(
                &input_wrappers,
                &mut output_wrappers,
                &input_events,
                &mut output_events,
                Some(block_start),
                None,
            )?
        };
        if let ProcessStatus::Sleep = status {
            // Plugin may sleep when idle, still valid to keep rendering.
        }

        let frames_to_write = (total_frames - block_start).min(block as u64) as usize;
        let main = &output_audio[main_port_index];
        for i in 0..frames_to_write {
            let (l, r) = match main_channels {
                0 => (0.0, 0.0),
                1 => (main[0][i], main[0][i]),
                _ => (main[0][i], main[1][i]),
            };
            if first_nonzero.is_none() && (l.abs() > 1e-6 || r.abs() > 1e-6) {
                first_nonzero = Some(written + i as u64);
            }
            peak = peak.max(l.abs()).max(r.abs());
            wav.write_sample(l)?;
            wav.write_sample(r)?;
        }
        written += frames_to_write as u64;
        block_start += block as u64;
    }

    wav.finalize()?;
    let stopped = started.stop_processing();
    plugin.deactivate(stopped);

    eprintln!("[probe] rendered {written} frames ({:.3}s) at {sr} Hz, block {block}, to {out_path}",
        written as f64 / sr as f64);
    eprintln!("[probe] plugin latency: {latency} samples, peak: {peak:.6}");
    match first_nonzero {
        Some(f) => eprintln!("[probe] first non-silent frame: {f} (requested note-on at {note_at})"),
        None => eprintln!("[probe] output is completely silent"),
    }

    if !param_events_for_report.is_empty() {
        let handle = plugin.plugin_handle();
        for (id, requested, frame) in &param_events_for_report {
            let now = params_ext.get_value(&handle, *id);
            let mut buf = [0u8; 256];
            let text = match params_ext.value_to_text(&handle, *id, *requested, &mut buf) {
                Ok(b) => String::from_utf8_lossy(b).into_owned(),
                Err(_) => String::new(),
            };
            eprintln!(
                "[probe] param id={} scheduled {requested} at frame {frame} (text {text:?}), current value after render: {:?}",
                id.get(),
                now
            );
        }
    }

    // Save a small sidecar with run facts for later inspection/tests.
    let meta = serde_json::json!({
        "wav": out_path,
        "sample_rate": sr,
        "block": block,
        "frames": written,
        "latency": latency,
        "peak": peak,
        "first_nonzero_frame": first_nonzero,
        "note_at": if opts.silent { None } else { Some(note_at) },
        "param_events": param_events_for_report.iter().map(|(id, v, f)| serde_json::json!({"id": id.get(), "value": v, "frame": f})).collect::<Vec<_>>(),
    });
    let meta_path = format!("{out_path}.json");
    let mut mf = File::create(&meta_path)?;
    serde_json::to_writer_pretty(&mut mf, &meta)?;
    writeln!(mf)?;
    eprintln!("[probe] wrote {meta_path}");

    Ok(())
}
