//! surge-seq audio host library.
//!
//! For M0 this crate only contains the CLAP host callback types plus a small set of
//! helpers used by the `m0-probe` binary. It will grow into the audio host described
//! in `docs/design.md`.

use clack_extensions::audio_ports::{
    AudioPortRescanFlags, HostAudioPorts, HostAudioPortsImpl,
};
use clack_extensions::log::{HostLog, HostLogImpl, LogSeverity};
use clack_extensions::note_ports::{
    HostNotePorts, HostNotePortsImpl, NoteDialects, NotePortRescanFlags,
};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags,
};
use clack_extensions::state::{HostState, HostStateImpl};
use clack_host::extensions::prelude::*;
use clack_host::prelude::*;

/// The CLAP host implementation used for every plugin instance.
pub struct SurgeSeqHost;

/// Host data shared between all threads. Must be `Send + Sync`.
#[derive(Default)]
pub struct HostShared {
    /// Print messages the plugin sends through the CLAP log extension to stderr.
    pub plugin_logs: bool,
}

impl<'a> SharedHandler<'a> for HostShared {
    fn request_restart(&self) {}
    fn request_process(&self) {}
    fn request_callback(&self) {}
}

impl HostLogImpl for HostShared {
    fn log(&self, severity: LogSeverity, message: &str) {
        if self.plugin_logs {
            eprintln!("[plugin {severity}] {message}");
        }
    }
}

impl HostParamsImplShared for HostShared {
    fn request_flush(&self) {}
}

/// Main-thread host data.
pub struct HostMainThread<'a> {
    pub shared: &'a HostShared,
}

impl<'a> MainThreadHandler<'a> for HostMainThread<'a> {}

impl HostStateImpl for HostMainThread<'_> {
    fn mark_dirty(&self) {}
}

impl HostParamsImplMainThread for HostMainThread<'_> {
    fn rescan(&self, _flags: ParamRescanFlags) {}
    fn clear(&self, _param_id: ClapId, _flags: ParamClearFlags) {}
}

impl HostAudioPortsImpl for HostMainThread<'_> {
    fn is_rescan_flag_supported(&self, _flag: AudioPortRescanFlags) -> bool {
        false
    }
    fn rescan(&self, _flags: AudioPortRescanFlags) {}
}

impl HostNotePortsImpl for HostMainThread<'_> {
    fn supported_dialects(&self) -> NoteDialects {
        NoteDialects::CLAP
    }
    fn rescan(&self, _flags: NotePortRescanFlags) {}
}

impl HostHandlers for SurgeSeqHost {
    type Shared<'a> = HostShared;
    type MainThread<'a> = HostMainThread<'a>;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Self::Shared<'_>) {
        builder
            .register::<HostLog>()
            .register::<HostState>()
            .register::<HostParams>()
            .register::<HostAudioPorts>()
            .register::<HostNotePorts>();
    }
}

/// Loads a CLAP bundle from `path`.
///
/// # Safety
/// Loading arbitrary shared libraries runs their code; only point this at trusted plugins.
pub fn load_entry<P: AsRef<std::ffi::OsStr>>(path: P) -> anyhow::Result<PluginEntry> {
    let entry = unsafe { PluginEntry::load(path) }?;
    Ok(entry)
}

/// Creates the host info reported to plugins.
pub fn host_info() -> HostInfo {
    HostInfo::new(
        "surge-seq",
        "surge-seq",
        "https://example.invalid/surge-seq",
        env!("CARGO_PKG_VERSION"),
    )
    .expect("host info strings contain no NUL bytes")
}

/// Instantiates a plugin from `entry`, choosing the plugin whose id matches `wanted_id`,
/// or the first plugin in the bundle if `wanted_id` is `None`.
pub fn instantiate(
    entry: &PluginEntry,
    wanted_id: Option<&str>,
    plugin_logs: bool,
) -> anyhow::Result<(PluginInstance<SurgeSeqHost>, String)> {
    let factory = entry
        .get_plugin_factory()
        .ok_or_else(|| anyhow::anyhow!("CLAP entry has no plugin factory"))?;

    let mut descriptor = factory.plugin_descriptors().next().ok_or_else(|| {
        anyhow::anyhow!("CLAP entry exposes no plugins")
    })?;
    let mut chosen_id = descriptor
        .id()
        .ok_or_else(|| anyhow::anyhow!("plugin descriptor has no id"))?
        .to_owned();

    if let Some(wanted) = wanted_id {
        descriptor = factory
            .plugin_descriptors()
            .find(|d| d.id().map(|id| id.to_bytes() == wanted.as_bytes()).unwrap_or(false))
            .ok_or_else(|| anyhow::anyhow!("plugin id {wanted:?} not found in bundle"))?;
        chosen_id = descriptor
            .id()
            .ok_or_else(|| anyhow::anyhow!("plugin descriptor has no id"))?
            .to_owned();
    }

    let info = host_info();
    let shared = HostShared { plugin_logs };

    let instance = PluginInstance::<SurgeSeqHost>::new(
        |_| HostShared {
            plugin_logs: shared.plugin_logs,
        },
        |shared| HostMainThread { shared },
        entry,
        &chosen_id,
        &info,
    )?;

    Ok((instance, chosen_id.to_string_lossy().into_owned()))
}
