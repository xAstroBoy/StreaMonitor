//! Settings editor: a draft copy of `AppConfig` edited in tabs and sent
//! back with `Control::set_config` on Save.
//!
//! Rule for every widget here: showing a value must never change it. Only
//! `DragValue`/`TextEdit`/`Checkbox`/`ComboBox` are used (no sliders, which
//! clamp on display), and paths are only rewritten when the text was edited.

use crate::theme;
use eframe::egui::{self, DragValue, RichText, Ui};
use parking_lot::Mutex;
use sm_core::config::{AppConfig, ProxyEntry, ProxyType, SiteOptions};
use sm_core::control::SiteSummary;
use sm_core::{ContainerFormat, EncoderType, ResolutionPref, VrConfig, VrProjection, VrStereoMode};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    General,
    Recording,
    Encoding,
    Recorder,
    Network,
    Web,
    Sites,
    Notifications,
    Import,
}
pub const TABS: [(Tab, &str); 9] = [
    (Tab::General, "General"),
    (Tab::Recording, "Recording"),
    (Tab::Encoding, "Encoding"),
    (Tab::Recorder, "Recorder"),
    (Tab::Network, "Network"),
    (Tab::Web, "Web server"),
    (Tab::Sites, "Sites"),
    (Tab::Notifications, "Notifications"),
    (Tab::Import, "Import"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathField {
    Downloads,
    NM3u8,
    WebStatic,
    Completed,
    LogDir,
}

pub struct SettingsState {
    pub draft: AppConfig,
    pub original: AppConfig,
    pub tab: Tab,
    pub import_text: String,
    new_tag: (String, String, String),
    /// Site whose cookies and headers are being edited (key of `site_options`).
    pub session_site: String,
    new_header: (String, String),
    picked: Arc<Mutex<Option<(PathField, PathBuf)>>>,
    pub autostart_registered: bool,
}

pub enum Outcome {
    None,
    Save(Box<AppConfig>),
    Import(String),
}

impl SettingsState {
    pub fn new(cfg: AppConfig) -> Self {
        Self {
            draft: cfg.clone(),
            original: cfg,
            tab: Tab::General,
            import_text: String::new(),
            new_tag: Default::default(),
            session_site: String::new(),
            new_header: Default::default(),
            picked: Arc::new(Mutex::new(None)),
            autostart_registered: crate::tray::autostart_enabled(),
        }
    }

    pub fn dirty(&self) -> bool {
        self.draft != self.original
    }

    /// The config changed underneath us (saved from the web UI, import...).
    /// Keep local edits if there are any.
    pub fn rebase(&mut self, cfg: AppConfig) {
        if !self.dirty() {
            self.draft = cfg.clone();
        }
        self.original = cfg;
    }
}

/// Number editor whose range limits what the user can enter but never
/// rewrites a stored value that is already outside it (DragValue clamps
/// on display by default, which would silently edit the config).
fn drag<N: egui::emath::Numeric>(value: &mut N) -> DragValue<'_> {
    DragValue::new(value).clamp_existing_to_range(false)
}

fn row(ui: &mut Ui, label: &str, hint: &str) {
    let r = ui.label(label);
    if !hint.is_empty() {
        r.on_hover_text(hint);
    }
}

fn grid(id: &str) -> egui::Grid {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 8.0]).min_col_width(190.0)
}

fn enum_combo<T: PartialEq + Copy>(ui: &mut Ui, id: &str, value: &mut T, options: &[(T, &str)]) {
    let current = options.iter().find(|(v, _)| v == value).map(|(_, n)| *n).unwrap_or("?");
    egui::ComboBox::from_id_salt(id).selected_text(current).width(220.0).show_ui(ui, |ui| {
        for (v, name) in options {
            if ui.selectable_label(value == v, *name).clicked() {
                *value = *v;
            }
        }
    });
}

fn text(ui: &mut Ui, value: &mut String, width: f32) {
    ui.add(egui::TextEdit::singleline(value).desired_width(width));
}

fn path_edit(ui: &mut Ui, st_picked: &Arc<Mutex<Option<(PathField, PathBuf)>>>, rt: &tokio::runtime::Handle, field: PathField, path: &mut PathBuf, folder: bool) {
    ui.horizontal(|ui| {
        let mut s = path.to_string_lossy().into_owned();
        if ui.add(egui::TextEdit::singleline(&mut s).desired_width(360.0)).changed() {
            *path = PathBuf::from(s);
        }
        if ui.button("Browse…").clicked() {
            let slot = Arc::clone(st_picked);
            let ctx = ui.ctx().clone();
            // Native dialog on a worker thread; the UI keeps running.
            rt.spawn_blocking(move || {
                let dlg = rfd::FileDialog::new();
                let res = if folder { dlg.pick_folder() } else { dlg.pick_file() };
                if let Some(p) = res {
                    *slot.lock() = Some((field, p));
                    ctx.request_repaint();
                }
            });
        }
    });
}

/// Draw the editor. Returns what the caller should do.
pub fn show(ui: &mut Ui, st: &mut SettingsState, sites: &[SiteSummary], rt: &tokio::runtime::Handle) -> Outcome {
    if let Some((field, p)) = st.picked.lock().take() {
        match field {
            PathField::Downloads => st.draft.downloads_dir = p,
            PathField::NM3u8 => st.draft.n_m3u8dl_path = p,
            PathField::WebStatic => st.draft.web_static_dir = p,
            PathField::Completed => st.draft.completed_dir = p,
            PathField::LogDir => st.draft.log_dir = p,
        }
    }

    let mut outcome = Outcome::None;
    ui.horizontal(|ui| {
        for (tab, name) in TABS {
            if ui.selectable_label(st.tab == tab, name).clicked() {
                st.tab = tab;
            }
        }
    });
    ui.separator();

    let footer_h = 44.0;
    egui::ScrollArea::vertical()
        .id_salt("settings_scroll")
        .max_height((ui.available_height() - footer_h).max(80.0))
        .auto_shrink([false, false])
        .show(ui, |ui| match st.tab {
            Tab::General => general(ui, st, rt),
            Tab::Recording => recording(ui, st, rt),
            Tab::Notifications => notifications(ui, st),
            Tab::Encoding => encoding(ui, st),
            Tab::Recorder => recorder_tuning(ui, st),
            Tab::Network => network(ui, st),
            Tab::Web => web(ui, st, rt),
            Tab::Sites => sites_tab(ui, st, sites),
            Tab::Import => {
                if import(ui, st, rt) {
                    outcome = Outcome::Import(st.import_text.clone());
                }
            }
        });

    ui.separator();
    ui.horizontal(|ui| {
        let dirty = st.dirty();
        let save = ui.add_enabled(dirty, theme::accent_button("Save"));
        #[cfg(test)]
        ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("probe_save"), save.rect));
        if save.clicked() {
            outcome = Outcome::Save(Box::new(st.draft.clone()));
        }
        if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
            st.draft = st.original.clone();
        }
        if ui.button("Defaults").on_hover_text("Reset every setting to its default (not saved until you press Save)").clicked() {
            let dir = st.draft.config_dir.clone();
            st.draft = AppConfig { config_dir: dir, ..AppConfig::default() };
        }
        if dirty {
            ui.label(RichText::new("Unsaved changes").color(theme::yellow()));
        }
    });
    outcome
}

fn general(ui: &mut Ui, st: &mut SettingsState, rt: &tokio::runtime::Handle) {
    let picked = Arc::clone(&st.picked);
    let c = &mut st.draft;
    theme::section(ui, "Paths");
    grid("g_paths").show(ui, |ui| {
        row(ui, "Downloads folder", "Where recordings are written");
        path_edit(ui, &picked, rt, PathField::Downloads, &mut c.downloads_dir, true);
        ui.end_row();
        row(ui, "N_m3u8DL-RE", "Path to the N_m3u8DL-RE executable");
        path_edit(ui, &picked, rt, PathField::NM3u8, &mut c.n_m3u8dl_path, false);
        ui.end_row();
        row(ui, "Config folder", "");
        ui.label(theme::dim(c.config_dir.to_string_lossy()));
        ui.end_row();
        row(ui, "Log folder", "Folder for streamonitor.log. Empty = the config folder.");
        path_edit(ui, &picked, rt, PathField::LogDir, &mut c.log_dir, true);
        ui.end_row();
    });

    theme::section(ui, "Window");
    ui.checkbox(&mut c.minimize_to_tray, "Minimize to system tray");
    ui.horizontal(|ui| {
        ui.checkbox(&mut c.auto_start_on_login, "Start with Windows");
        if st.autostart_registered {
            ui.label(RichText::new("registered in HKCU\\…\\Run").color(theme::green()).small());
        } else {
            ui.label(theme::dim("not registered").small());
        }
    });
    ui.checkbox(&mut c.incognito_mode, "Incognito mode")
        .on_hover_text("Start minimized, show only models with errors and hide previews");

    theme::section(ui, "Behaviour");
    grid("g_behaviour").show(ui, |ui| {
        row(ui, "Minimum free disk", "Recording stops below this much free space");
        ui.add(drag(&mut c.min_free_disk_percent).range(0.0..=100.0).speed(0.1).suffix(" %"));
        ui.end_row();
        row(ui, "Log level", "");
        let mut lvl = c.log_level.as_str();
        let before = lvl;
        egui::ComboBox::from_id_salt("log_level").selected_text(lvl).width(120.0).show_ui(ui, |ui| {
            for l in ["trace", "debug", "info", "warn", "error"] {
                ui.selectable_value(&mut lvl, l, l);
            }
        });
        if lvl != before {
            c.log_level = lvl.to_owned();
        }
        ui.end_row();
    });
    ui.checkbox(&mut c.debug, "Debug mode");
    ui.checkbox(&mut c.auto_remove_non_existent, "Remove models whose account no longer exists");
    ui.checkbox(&mut c.spy_private_enabled, "Record private shows when spying is possible");

    theme::section(ui, "StripChat cookies");
    ui.label(theme::dim("Optional. Paste the Cookie header of a logged-in session.").small());
    ui.add(egui::TextEdit::multiline(&mut c.stripchat_cookies).desired_rows(2).desired_width(f32::INFINITY));

    theme::section(ui, "StripChat stream keys");
    ui.label(
        theme::dim("Optional. URL of a JSON object {pkey: pdkey}; its keys are merged into the key store at start-up. Empty = never fetched.")
            .small(),
    );
    ui.add(egui::TextEdit::singleline(&mut c.mouflon_keys_url).hint_text("https://…").desired_width(f32::INFINITY));
}

fn recording(ui: &mut Ui, st: &mut SettingsState, rt: &tokio::runtime::Handle) {
    let picked = Arc::clone(&st.picked);
    let c = &mut st.draft;
    theme::section(ui, "Output");
    grid("r_out").show(ui, |ui| {
        row(ui, "Container", "");
        enum_combo(ui, "container", &mut c.container, &[
            (ContainerFormat::Mkv, "Matroska (.mkv)"),
            (ContainerFormat::Mp4, "MP4 (.mp4)"),
            (ContainerFormat::Ts, "MPEG-TS (.ts)"),
        ]);
        ui.end_row();
        row(ui, "Wanted height", "Video height in pixels. 99999 = best available");
        ui.horizontal(|ui| {
            ui.add(drag(&mut c.resolution).range(0..=99999));
            for (label, v) in [("Best", 99999u32), ("2160", 2160), ("1080", 1080), ("720", 720), ("480", 480)] {
                if ui.small_button(label).clicked() {
                    c.resolution = v;
                }
            }
        });
        ui.end_row();
        row(ui, "Resolution match", "");
        enum_combo(ui, "respref", &mut c.resolution_pref, &[
            (ResolutionPref::Closest, "Closest"),
            (ResolutionPref::Exact, "Exact only"),
            (ResolutionPref::ExactOrLeastHigher, "Exact or next higher"),
            (ResolutionPref::ExactOrHighestLower, "Exact or next lower"),
        ]);
        ui.end_row();
        row(ui, "File name format", "Tokens: {model} {site} {datetime}");
        text(ui, &mut c.filename_format, 360.0);
        ui.end_row();
        row(ui, "Folder format", "Tokens: {model} {site}");
        text(ui, &mut c.folder_format, 360.0);
        ui.end_row();
    });

    theme::section(ui, "Splitting");
    grid("r_split").show(ui, |ui| {
        row(ui, "Mode", "");
        enum_combo(ui, "recmode", &mut c.recording_mode, &[
            (0, "Continuous (one file per stream)"),
            (1, "Split by size"),
            (2, "Split by duration"),
        ]);
        ui.end_row();
        row(ui, "Chunk size", "Used when splitting by size");
        ui.add(drag(&mut c.chunk_size_mb).range(1..=1_000_000).suffix(" MB"));
        ui.end_row();
        row(ui, "Chunk duration", "Used when splitting by duration");
        ui.add(drag(&mut c.chunk_duration_min).range(1..=100_000).suffix(" min"));
        ui.end_row();
        row(ui, "Segment time", "Segment length in seconds, 0 = off");
        ui.add(drag(&mut c.segment_time).range(0..=86_400).suffix(" s"));
        ui.end_row();
        row(
            ui,
            "Resume window",
            "How long a recording rides out an interruption (stream gone, private, network errors)\nbefore the file is closed. Within this time the show continues in the same file.",
        );
        ui.add(drag(&mut c.resume_grace_sec).range(0..=3600).suffix(" s"));
        ui.end_row();
    });
    ui.checkbox(&mut c.split_on_orientation_change, "Start a new file when a mobile stream turns between portrait and landscape")
        .on_hover_text("Off: the show stays in one file, which is moved to the matching folder when it is finished.");

    theme::section(ui, "Limits and finished recordings");
    grid("r_after").show(ui, |ui| {
        row(ui, "Simultaneous recordings", "Recordings allowed at the same time. 0 = unlimited.");
        ui.add(drag(&mut c.max_concurrent_recordings).range(0..=10_000).custom_formatter(|v, _| {
            if v == 0.0 { "unlimited".to_owned() } else { format!("{v:.0}") }
        }));
        ui.end_row();
        row(ui, "Move finished recordings to", "Into a folder per model. Empty = leave them in the downloads folder.");
        path_edit(ui, &picked, rt, PathField::Completed, &mut c.completed_dir, true);
        ui.end_row();
        row(
            ui,
            "Run after each recording",
            "Program run for every finished recording, without a shell, one at a time.\nPlaceholders: {file} {site} {username} {dir}",
        );
        text(ui, &mut c.post_process_command, 460.0);
        ui.end_row();
    });

    theme::section(ui, "Previews and contact sheets");
    ui.checkbox(&mut c.enable_preview_capture, "Capture live preview frames while recording");
    ui.checkbox(&mut c.thumbnail_enabled, "Write a contact sheet next to each recording");
    grid("r_thumb").show(ui, |ui| {
        row(ui, "Sheet width", "");
        ui.add(drag(&mut c.thumbnail_width).range(160..=7680).suffix(" px"));
        ui.end_row();
        row(ui, "Sheet columns", "");
        ui.add(drag(&mut c.thumbnail_columns).range(1..=20));
        ui.end_row();
        row(ui, "Sheet rows", "");
        ui.add(drag(&mut c.thumbnail_rows).range(1..=20));
        ui.end_row();
        row(ui, "Video decoder", "cpu (default); gpu: NVIDIA NVDEC; auto: GPU for the open live view when available, CPU otherwise");
        let mut dec = match c.video_decoder.to_ascii_lowercase().as_str() {
            "gpu" => "gpu",
            "auto" => "auto",
            _ => "cpu",
        };
        let before = dec;
        egui::ComboBox::from_id_salt("video_decoder").selected_text(dec).width(120.0).show_ui(ui, |ui| {
            for d in ["cpu", "gpu", "auto"] {
                ui.selectable_value(&mut dec, d, d);
            }
        });
        if dec != before {
            c.video_decoder = dec.to_owned();
        }
        ui.end_row();
    });
}

fn encoding(ui: &mut Ui, st: &mut SettingsState) {
    let e = &mut st.draft.encoding;
    theme::section(ui, "Video");
    grid("e_video").show(ui, |ui| {
        row(ui, "Encoder", "For re-encoding tools. Recording is always a stream copy (no CPU cost).");
        enum_combo(ui, "encoder", &mut e.encoder, &[
            (EncoderType::Copy, "Copy (no re-encode)"),
            (EncoderType::X265, "x265 (HEVC, CPU)"),
            (EncoderType::X264, "x264 (H.264, CPU)"),
            (EncoderType::NvencHevc, "NVENC HEVC (GPU)"),
            (EncoderType::NvencH264, "NVENC H.264 (GPU)"),
        ]);
        ui.end_row();
        row(ui, "CUDA decoding", "");
        ui.checkbox(&mut e.enable_cuda, "Enable");
        ui.end_row();
        row(ui, "CRF", "Lower = better quality, larger file (18-28 typical)");
        ui.add(drag(&mut e.crf).range(0..=51));
        ui.end_row();
        row(ui, "Preset", "");
        ui.horizontal(|ui| {
            text(ui, &mut e.preset, 120.0);
            egui::ComboBox::from_id_salt("preset_pick").selected_text("pick").width(90.0).show_ui(ui, |ui| {
                for p in ["ultrafast", "superfast", "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow", "p1", "p4", "p7"] {
                    if ui.selectable_label(e.preset == p, p).clicked() {
                        e.preset = p.to_owned();
                    }
                }
            });
        });
        ui.end_row();
        row(ui, "Max width", "0 = no limit");
        ui.add(drag(&mut e.max_width).range(0..=16384));
        ui.end_row();
        row(ui, "Max height", "0 = no limit");
        ui.add(drag(&mut e.max_height).range(0..=16384));
        ui.end_row();
        row(ui, "Threads", "0 = automatic");
        ui.add(drag(&mut e.threads).range(0..=256));
        ui.end_row();
    });
    theme::section(ui, "Audio");
    grid("e_audio").show(ui, |ui| {
        row(ui, "Copy audio", "");
        ui.checkbox(&mut e.copy_audio, "No re-encode");
        ui.end_row();
        row(ui, "Audio bitrate", "Used when audio is re-encoded");
        ui.add(drag(&mut e.audio_bitrate).range(32..=512).suffix(" kbps"));
        ui.end_row();
    });
}

fn recorder_tuning(ui: &mut Ui, st: &mut SettingsState) {
    let f = &mut st.draft.recorder;
    theme::section(ui, "Stream handling");
    ui.label(theme::dim("Stall detection and restart tuning. The defaults suit most connections.").small());
    grid("f_tune").show(ui, |ui| {
        macro_rules! int {
            ($label:expr, $hint:expr, $field:expr, $range:expr, $suffix:expr) => {
                row(ui, $label, $hint);
                ui.add(drag(&mut $field).range($range).suffix($suffix));
                ui.end_row();
            };
        }
        int!("Write timeout", "The muxer may stall this long x6 (slow disk) before it is restarted", f.rw_timeout_sec, 1..=600, " s");
        int!("Max restarts", "Per recording before giving up", f.max_restarts, 0..=1000, "");
        int!("Close timeout", "Time to finish a file", f.graceful_quit_timeout_sec, 0..=600, " s");
        int!("Startup grace", "No stall checks during this time", f.startup_grace_sec, 0..=600, " s");
        int!("Suspect stall after", "", f.suspect_stall_sec, 1..=3600, " s");
        int!("Stall when time frozen", "", f.stall_same_time_sec, 1..=3600, " s");
        row(ui, "Low speed threshold", "Speed below this counts as slow (1.0 = realtime)");
        ui.add(drag(&mut f.speed_low_threshold).range(0.0..=1.0).speed(0.01));
        ui.end_row();
        int!("Low speed sustain", "", f.speed_low_sustain_sec, 1..=3600, " s");
    });
    if ui.button("Reset recorder tuning").clicked() {
        *f = Default::default();
    }
}

/// Compile-time guard: these patterns name every field, so adding a field
/// to a config struct in sm-core fails the build here until the editor
/// (and this list) knows about it.
#[allow(dead_code)]
fn every_field_has_a_widget(c: AppConfig) {
    let AppConfig {
        config_dir: _,      // General (read-only)
        downloads_dir: _,   // General
        n_m3u8dl_path: _,   // General
        container: _,       // Recording
        resolution: _,      // Recording
        resolution_pref: _, // Recording
        segment_time: _,    // Recording
        filename_format: _, // Recording
        folder_format: _,   // Recording
        recording_mode: _,  // Recording
        chunk_size_mb: _,   // Recording
        chunk_duration_min: _, // Recording
        resume_grace_sec: _, // Recording
        split_on_orientation_change: _, // Recording
        user_agent: _,      // Network
        verify_ssl: _,      // Network
        http_timeout_sec: _, // Network
        proxy_enabled: _,   // Network
        proxies,            // Network
        proxy_max_failures: _, // Network
        proxy_disable_sec: _, // Network
        proxy_auto_disable: _, // Network
        vpn_enabled: _,     // Network
        web_enabled: _,     // Web
        web_host: _,        // Web
        web_port: _,        // Web
        web_username: _,    // Web
        web_password: _,    // Web
        web_extension_clients, // Web
        web_static_dir: _,  // Web
        min_free_disk_percent: _, // General
        minimize_to_tray: _, // General
        auto_start_on_login: _, // General
        incognito_mode: _,  // General
        debug: _,           // General
        log_level: _,       // General
        auto_remove_non_existent: _, // General
        spy_private_enabled: _, // General
        stripchat_cookies: _, // General
        enable_preview_capture: _, // Recording
        thumbnail_enabled: _, // Recording
        thumbnail_width: _, // Recording
        thumbnail_columns: _, // Recording
        thumbnail_rows: _,  // Recording
        site_options,       // Sites
        site_vr_defaults,   // Sites
        encoding,           // Encoding
        recorder,           // Recorder
        site_min_request_interval_ms: _, // Sites
        startup_stagger_ms: _, // Network
        max_concurrent_recordings: _, // Recording
        notifications,      // Notifications
        completed_dir: _,   // Recording
        post_process_command: _, // Recording
        log_dir: _,         // General
        mouflon_keys_url: _, // General
        video_decoder: _,   // Recording
    } = c;
    for ProxyEntry { url: _, proxy_type: _, rolling: _, enabled: _, name: _ } in proxies {}
    for sm_core::config::ExtensionClient { origin: _, client_id: _, name: _, peer: _, added: _ } in web_extension_clients {}
    for sm_core::config::NotifyHook { enabled: _, url: _, command: _, events: _ } in notifications {}
    for SiteOptions { enabled: _, quality: _, cookies: _, extra_headers: _ } in site_options.into_values() {}
    for VrConfig { projection: _, stereo_mode: _, fov: _, embed_metadata: _, custom_tags: _ } in site_vr_defaults.into_values() {}
    let sm_core::EncodingConfig {
        encoder: _,
        enable_cuda: _,
        crf: _,
        preset: _,
        audio_bitrate: _,
        copy_audio: _,
        max_width: _,
        max_height: _,
        threads: _,
    } = encoding;
    let sm_core::config::RecorderTuning {
        rw_timeout_sec: _,
        max_restarts: _,
        graceful_quit_timeout_sec: _,
        startup_grace_sec: _,
        suspect_stall_sec: _,
        stall_same_time_sec: _,
        speed_low_threshold: _,
        speed_low_sustain_sec: _,
    } = recorder;
}

const PROXY_TYPES: [(ProxyType, &str); 7] = [
    (ProxyType::None, "none"),
    (ProxyType::Http, "http"),
    (ProxyType::Https, "https"),
    (ProxyType::Socks4, "socks4"),
    (ProxyType::Socks4a, "socks4a"),
    (ProxyType::Socks5, "socks5"),
    (ProxyType::Socks5h, "socks5h"),
];

fn network(ui: &mut Ui, st: &mut SettingsState) {
    let c = &mut st.draft;
    theme::section(ui, "HTTP");
    grid("n_http").show(ui, |ui| {
        row(ui, "User agent", "");
        text(ui, &mut c.user_agent, 460.0);
        ui.end_row();
        row(ui, "Timeout", "");
        ui.add(drag(&mut c.http_timeout_sec).range(1..=600).suffix(" s"));
        ui.end_row();
        row(ui, "TLS", "");
        ui.checkbox(&mut c.verify_ssl, "Verify certificates");
        ui.end_row();
        row(ui, "VPN", "");
        ui.checkbox(&mut c.vpn_enabled, "A VPN is in use");
        ui.end_row();
        row(
            ui,
            "Startup stagger",
            "Gap between the first status checks of the models of one site when monitoring starts.\n0 = all at once. Per-site request pacing is on the Sites tab.",
        );
        ui.add(drag(&mut c.startup_stagger_ms).range(0..=60_000).suffix(" ms"));
        ui.end_row();
    });

    theme::section(ui, "Proxies");
    ui.checkbox(&mut c.proxy_enabled, "Use proxies");
    grid("n_proxy").show(ui, |ui| {
        row(ui, "Auto-disable failing proxies", "");
        ui.checkbox(&mut c.proxy_auto_disable, "Enable");
        ui.end_row();
        row(ui, "Failures before disabling", "");
        ui.add(drag(&mut c.proxy_max_failures).range(1..=1000));
        ui.end_row();
        row(ui, "Disable for", "");
        ui.add(drag(&mut c.proxy_disable_sec).range(1..=86_400).suffix(" s"));
        ui.end_row();
    });
    ui.add_space(4.0);
    let mut remove = None;
    let mut swap = None;
    let n = c.proxies.len();
    for (i, p) in c.proxies.iter_mut().enumerate() {
        ui.push_id(("proxy", i), |ui| {
            theme::card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut p.enabled, "");
                    enum_combo_small(ui, &mut p.proxy_type);
                    ui.add(egui::TextEdit::singleline(&mut p.url).hint_text("host:port or user:pass@host:port").desired_width(300.0));
                    ui.add(egui::TextEdit::singleline(&mut p.name).hint_text("name").desired_width(110.0));
                    ui.checkbox(&mut p.rolling, "Rolling").on_hover_text("The proxy rotates its exit IP by itself");
                    if ui.add_enabled(i > 0, egui::Button::new("⏶").small()).clicked() {
                        swap = Some((i, i - 1));
                    }
                    if ui.add_enabled(i + 1 < n, egui::Button::new("⏷").small()).clicked() {
                        swap = Some((i, i + 1));
                    }
                    if ui.small_button("🗑").on_hover_text("Remove proxy").clicked() {
                        remove = Some(i);
                    }
                });
            });
        });
    }
    if let Some((a, b)) = swap {
        c.proxies.swap(a, b);
    }
    if let Some(i) = remove {
        c.proxies.remove(i);
    }
    if ui.button("+ Add proxy").clicked() {
        c.proxies.push(ProxyEntry::default());
    }
}

fn enum_combo_small(ui: &mut Ui, value: &mut ProxyType) {
    let current = PROXY_TYPES.iter().find(|(v, _)| v == value).map(|(_, n)| *n).unwrap_or("?");
    egui::ComboBox::from_id_salt("ptype").selected_text(current).width(80.0).show_ui(ui, |ui| {
        for (v, name) in PROXY_TYPES {
            ui.selectable_value(value, v, name);
        }
    });
}

fn web(ui: &mut Ui, st: &mut SettingsState, rt: &tokio::runtime::Handle) {
    let picked = Arc::clone(&st.picked);
    let c = &mut st.draft;
    theme::section(ui, "Web interface");
    ui.checkbox(&mut c.web_enabled, "Enable the web server");
    grid("w_web").show(ui, |ui| {
        row(ui, "Listen address", "0.0.0.0 = all interfaces");
        text(ui, &mut c.web_host, 200.0);
        ui.end_row();
        row(ui, "Port", "");
        ui.add(drag(&mut c.web_port).range(1..=65535));
        ui.end_row();
        row(ui, "Username", "");
        text(ui, &mut c.web_username, 200.0);
        ui.end_row();
        row(ui, "Password", "");
        ui.add(egui::TextEdit::singleline(&mut c.web_password).password(true).desired_width(200.0));
        ui.end_row();
        row(ui, "Static files folder", "");
        path_edit(ui, &picked, rt, PathField::WebStatic, &mut c.web_static_dir, true);
        ui.end_row();
    });
    ui.label(theme::dim("Changing address or port takes effect after a restart.").small());

    theme::section(ui, "Allowed browser extensions");
    ui.label(theme::dim("Extensions answered \"Always allow\" sign in without the password. Any other asks in a popup here first.").small());
    if c.web_extension_clients.is_empty() {
        ui.label(theme::dim("None yet."));
    }
    let mut remove = None;
    for (i, e) in c.web_extension_clients.iter().enumerate() {
        ui.horizontal(|ui| {
            let since = chrono::DateTime::from_timestamp(e.added, 0).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default();
            ui.label(format!("{} at {}", if e.name.is_empty() { "Browser extension" } else { &e.name }, e.peer));
            ui.label(theme::dim(format!("{} · since {since}", e.origin)).small());
            if ui.small_button("Remove").on_hover_text("It will have to ask again").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        c.web_extension_clients.remove(i);
    }
}

/// Key used for a site in `site_options` / `site_vr_defaults`: an existing
/// entry under the display name wins, otherwise the slug.
fn site_key<V>(map: &std::collections::BTreeMap<String, V>, s: &SiteSummary) -> String {
    if !map.contains_key(&s.slug) && map.contains_key(&s.name) {
        s.name.clone()
    } else {
        s.slug.clone()
    }
}

fn sites_tab(ui: &mut Ui, st: &mut SettingsState, sites: &[SiteSummary]) {
    theme::section(ui, "Per-site options");
    ui.label(theme::dim("Quality 0 uses the global wanted height.").small());

    // Sites known to the monitor plus any extra keys already in the config.
    let mut entries: Vec<(String, String, u32)> = sites
        .iter()
        .map(|s| (site_key(&st.draft.site_options, s), s.name.clone(), s.color))
        .collect();
    for k in st.draft.site_options.keys() {
        if !entries.iter().any(|(key, _, _)| key == k) {
            entries.push((k.clone(), k.clone(), 0x808080));
        }
    }

    for k in st.draft.site_min_request_interval_ms.keys() {
        if !entries.iter().any(|(key, _, _)| key == k) {
            entries.push((k.clone(), k.clone(), 0x808080));
        }
    }

    egui::Grid::new("s_sites").num_columns(6).spacing([16.0, 6.0]).striped(true).show(ui, |ui| {
        ui.label(theme::dim("Site"));
        ui.label(theme::dim("Enabled"));
        ui.label(theme::dim("Quality override"));
        ui.label(theme::dim("Request gap")).on_hover_text("Smallest gap between two status requests to the site. 0 = no pacing.");
        ui.label(theme::dim("Session")).on_hover_text("Cookies and extra request headers for the site");
        ui.label(theme::dim("VR default"));
        ui.end_row();
        for (key, name, color) in &entries {
            ui.push_id(key, |ui| {
                ui.label(RichText::new(name).color(theme::site_color(*color)));
            });
            // Edit a copy and only store it when it differs, so that just
            // looking at this tab never adds entries to the config.
            let cur = st.draft.site_options.get(key).cloned().unwrap_or_default();
            let mut opts = cur.clone();
            ui.push_id((key, "en"), |ui| ui.checkbox(&mut opts.enabled, ""));
            ui.push_id((key, "q"), |ui| {
                ui.add(drag(&mut opts.quality).range(0..=99999).custom_formatter(|v, _| {
                    if v == 0.0 { "global".to_owned() } else { format!("{v:.0}") }
                }));
            });
            if opts != cur {
                st.draft.site_options.insert(key.clone(), opts);
            }
            // Request pacing lives in its own map, keyed by slug.
            let gap_cur = st.draft.site_min_request_interval_ms.get(key).copied();
            let mut gap = gap_cur.unwrap_or(0);
            ui.push_id((key, "gap"), |ui| {
                ui.add(
                    drag(&mut gap)
                        .range(0..=600_000)
                        .custom_formatter(|v, _| if v == 0.0 { "off".to_owned() } else { format!("{v:.0} ms") })
                        .custom_parser(|s| {
                            let s = s.trim();
                            if s.eq_ignore_ascii_case("off") {
                                Some(0.0)
                            } else {
                                s.trim_end_matches("ms").trim().parse::<f64>().ok()
                            }
                        }),
                );
            });
            if gap != gap_cur.unwrap_or(0) {
                if gap == 0 {
                    st.draft.site_min_request_interval_ms.remove(key);
                } else {
                    st.draft.site_min_request_interval_ms.insert(key.clone(), gap);
                }
            }
            ui.push_id((key, "sess"), |ui| {
                let n = st.draft.site_options.get(key).map_or(0, |o| usize::from(!o.cookies.is_empty()) + o.extra_headers.len());
                let label = if n == 0 { "Edit…".to_owned() } else { format!("Edit… ({n})") };
                if ui.selectable_label(st.session_site == *key, label).clicked() {
                    st.session_site = if st.session_site == *key { String::new() } else { key.clone() };
                }
            });
            let has_vr = st.draft.site_vr_defaults.contains_key(key);
            let mut vr_on = has_vr;
            ui.push_id((key, "vr"), |ui| ui.checkbox(&mut vr_on, if has_vr { "custom" } else { "" }));
            if vr_on && !has_vr {
                st.draft.site_vr_defaults.insert(key.clone(), VrConfig { projection: VrProjection::Fisheye180, stereo_mode: VrStereoMode::SideBySide, ..VrConfig::default() });
            } else if !vr_on && has_vr {
                st.draft.site_vr_defaults.remove(key);
            }
            ui.end_row();
        }
    });

    if !st.session_site.is_empty() {
        session_editor(ui, st);
    }

    if !st.draft.site_vr_defaults.is_empty() {
        theme::section(ui, "VR defaults");
        ui.label(theme::dim("Applied to new recordings of a site so players detect the projection.").small());
    }
    let new_tag = &mut st.new_tag;
    for (key, vr) in st.draft.site_vr_defaults.iter_mut() {
        ui.push_id(("vr", key), |ui| {
            theme::card().show(ui, |ui| {
                ui.label(RichText::new(key).strong());
                grid("vr_grid").show(ui, |ui| {
                    row(ui, "Projection", "");
                    enum_combo(ui, "proj", &mut vr.projection, &[
                        (VrProjection::None, "None (flat)"),
                        (VrProjection::Fisheye180, "Fisheye 180°"),
                        (VrProjection::Equirect360, "Equirectangular 360°"),
                        (VrProjection::Equirect180, "Equirectangular 180°"),
                        (VrProjection::Cubemap, "Cubemap"),
                        (VrProjection::Eac, "Equi-angular cubemap"),
                    ]);
                    ui.end_row();
                    row(ui, "Stereo layout", "");
                    enum_combo(ui, "stereo", &mut vr.stereo_mode, &[
                        (VrStereoMode::Mono, "Mono"),
                        (VrStereoMode::SideBySide, "Side by side"),
                        (VrStereoMode::TopBottom, "Top / bottom"),
                        (VrStereoMode::Custom, "Custom"),
                    ]);
                    ui.end_row();
                    row(ui, "Field of view", "");
                    ui.add(drag(&mut vr.fov).range(1..=360).suffix("°"));
                    ui.end_row();
                    row(ui, "Metadata", "");
                    ui.checkbox(&mut vr.embed_metadata, "Embed in the file");
                    ui.end_row();
                });
                ui.label(theme::dim("Custom tags").small());
                let mut del = None;
                for (k, v) in vr.custom_tags.iter_mut() {
                    ui.horizontal(|ui| {
                        ui.label(k);
                        ui.push_id(k, |ui| text(ui, v, 200.0));
                        if ui.small_button("🗑").clicked() {
                            del = Some(k.clone());
                        }
                    });
                }
                if let Some(k) = del {
                    vr.custom_tags.remove(&k);
                }
                ui.horizontal(|ui| {
                    let mine = new_tag.0 == *key;
                    let (mut k, mut v) = if mine { (new_tag.1.clone(), new_tag.2.clone()) } else { Default::default() };
                    let a = ui.add(egui::TextEdit::singleline(&mut k).hint_text("tag").desired_width(120.0)).changed();
                    let b = ui.add(egui::TextEdit::singleline(&mut v).hint_text("value").desired_width(200.0)).changed();
                    if a || b {
                        *new_tag = (key.clone(), k.clone(), v.clone());
                    }
                    if ui.add_enabled(!k.trim().is_empty(), egui::Button::new("Add tag")).clicked() {
                        vr.custom_tags.insert(k.trim().to_owned(), v);
                        *new_tag = Default::default();
                    }
                });
            });
        });
    }
}

/// Cookies and extra request headers of the site picked on the Sites tab.
fn session_editor(ui: &mut Ui, st: &mut SettingsState) {
    let key = st.session_site.clone();
    theme::section(ui, &format!("Session for {key}"));
    ui.label(theme::dim("Sent with every request to the site. Use the Cookie header of your own logged-in browser session.").small());
    // As in the table above: edit a copy, store it only when it changed.
    let cur = st.draft.site_options.get(&key).cloned().unwrap_or_default();
    let mut opts = cur.clone();
    theme::card().show(ui, |ui| {
        ui.label("Cookies");
        ui.add(egui::TextEdit::multiline(&mut opts.cookies).hint_text("name=value; name2=value2").desired_rows(2).desired_width(f32::INFINITY));
        ui.add_space(4.0);
        ui.label("Extra headers");
        let mut remove = None;
        egui::Grid::new("sess_headers").num_columns(3).spacing([8.0, 6.0]).show(ui, |ui| {
            for (name, value) in opts.extra_headers.iter_mut() {
                ui.label(RichText::new(name).monospace());
                ui.push_id(("hv", name), |ui| ui.add(egui::TextEdit::singleline(value).desired_width(420.0)));
                if ui.push_id(("hx", name), |ui| ui.small_button("✖")).inner.on_hover_text("Remove header").clicked() {
                    remove = Some(name.clone());
                }
                ui.end_row();
            }
            ui.add(egui::TextEdit::singleline(&mut st.new_header.0).hint_text("Header name").desired_width(160.0));
            ui.add(egui::TextEdit::singleline(&mut st.new_header.1).hint_text("Value").desired_width(420.0));
            let name = st.new_header.0.trim().to_owned();
            // Header names are tokens: no spaces, colons or control characters.
            let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_graphic() && c != ':');
            if ui.add_enabled(valid, egui::Button::new("Add")).clicked() {
                opts.extra_headers.insert(name, st.new_header.1.trim().to_owned());
                st.new_header = Default::default();
            }
            ui.end_row();
        });
        if let Some(name) = remove {
            opts.extra_headers.remove(&name);
        }
    });
    if opts != cur {
        st.draft.site_options.insert(key, opts);
    }
}

fn notifications(ui: &mut Ui, st: &mut SettingsState) {
    let c = &mut st.draft;
    theme::section(ui, "Webhooks and commands");
    ui.label(
        theme::dim(
            "Each entry is called when one of its events happens. A webhook receives a POST with the JSON body \
             {event, site, username, status, file, ts}. Placeholders {event} {site} {username} {status} {file} \
             are replaced in the URL and in the command. Commands run without a shell.",
        )
        .small(),
    );
    let mut remove = None;
    for (i, hook) in c.notifications.iter_mut().enumerate() {
        ui.push_id(("hook", i), |ui| {
            theme::card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut hook.enabled, "Enabled");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("✖").on_hover_text("Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                });
                grid("hook_grid").show(ui, |ui| {
                    row(ui, "Webhook URL", "");
                    ui.add(egui::TextEdit::singleline(&mut hook.url).hint_text("https://…").desired_width(520.0));
                    ui.end_row();
                    row(ui, "Command", "");
                    ui.add(egui::TextEdit::singleline(&mut hook.command).desired_width(520.0));
                    ui.end_row();
                    row(ui, "Events", "None ticked = every event");
                    ui.horizontal(|ui| {
                        for ev in sm_core::config::NOTIFY_EVENTS {
                            let pos = hook.events.iter().position(|e| e.eq_ignore_ascii_case(ev));
                            let mut on = pos.is_some();
                            if ui.checkbox(&mut on, ev).changed() {
                                match pos {
                                    Some(p) => {
                                        hook.events.remove(p);
                                    }
                                    None => hook.events.push(ev.to_owned()),
                                }
                            }
                        }
                        // Events this build does not know are kept as they are.
                        let other = hook.events.iter().filter(|e| !sm_core::config::NOTIFY_EVENTS.iter().any(|k| k.eq_ignore_ascii_case(e))).count();
                        if other > 0 {
                            ui.label(theme::dim(format!("+{other} other")).small());
                        } else if hook.events.is_empty() {
                            ui.label(theme::dim("all events").small());
                        }
                    });
                    ui.end_row();
                });
            });
        });
    }
    if let Some(i) = remove {
        c.notifications.remove(i);
    }
    if ui.button("+ Add notification").clicked() {
        c.notifications.push(sm_core::config::NotifyHook::default());
    }
}

fn import(ui: &mut Ui, st: &mut SettingsState, rt: &tokio::runtime::Handle) -> bool {
    theme::section(ui, "Import models from the Python StreaMonitor");
    ui.label(theme::dim("Paste the contents of the Python version's config.json, or load the file."));
    ui.horizontal(|ui| {
        if ui.button("Load file…").clicked() {
            let slot = Arc::clone(&IMPORT_SLOT);
            let ctx = ui.ctx().clone();
            rt.spawn_blocking(move || {
                if let Some(p) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() {
                    if let Ok(s) = std::fs::read_to_string(p) {
                        *slot.lock() = Some(s);
                        ctx.request_repaint();
                    }
                }
            });
        }
        if ui.button("Clear").clicked() {
            st.import_text.clear();
        }
    });
    if let Some(s) = IMPORT_SLOT.lock().take() {
        st.import_text = s;
    }
    ui.add(
        egui::TextEdit::multiline(&mut st.import_text)
            .code_editor()
            .desired_rows(12)
            .desired_width(f32::INFINITY),
    );
    ui.add_enabled(!st.import_text.trim().is_empty(), theme::accent_button("Import")).clicked()
}

static IMPORT_SLOT: std::sync::LazyLock<Arc<Mutex<Option<String>>>> = std::sync::LazyLock::new(|| Arc::new(Mutex::new(None)));
