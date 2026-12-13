//! Recording file management (port of web_files.cpp).
//!   GET  /api/files/roots              folders in downloads/ and unprocessed*/
//!   GET  /api/files?root=&folder=      files of one folder
//!   GET  /api/files/download?root=&folder=&file=[&dl=1]   one file, with Range
//!   POST /api/files/delete             {root, folder, files:[...]}
//!   POST /api/files/move               {root, folder} | {all:true}  → unprocessed
//!   POST /api/files/merge              {root, folder, files?, output?, deleteSources?}
//!   POST /api/files/process            {root, folder} | {all:true}  → StripHelper
//!   GET  /api/files/jobs[/{id}]        merge / process job status
//! A path is never taken from the client as it is: the root must be one of
//! the known roots, and folder and file names must stay inside it.

use crate::state::{bad, fail, reply, AppState, Js};
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use sm_core::BotState;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::UNIX_EPOCH;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Job {
    id: String,
    kind: &'static str,
    folder: String,
    output: String,
    inputs: Vec<String>,
    state: &'static str,
    message: String,
    log: String,
    output_bytes: u64,
    started_at: i64,
    finished_at: i64,
}

impl Job {
    fn json(&self) -> Value {
        json!({
            "id": self.id, "kind": self.kind, "folder": self.folder, "output": self.output, "inputs": self.inputs,
            "state": self.state, "message": self.message, "log": self.log,
            "outputBytes": self.output_bytes, "startedAt": self.started_at, "finishedAt": self.finished_at,
        })
    }
}

#[derive(Default)]
pub struct Jobs {
    map: Mutex<BTreeMap<String, Job>>,
    seq: AtomicU32,
}

impl Jobs {
    fn add(&self, kind: &'static str, folder: String, output: String, inputs: Vec<String>) -> Job {
        let n = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let job = Job { id: format!("{n}-{}", now_stamp()), kind, folder, output, inputs, state: "queued", started_at: now_ms(), ..Default::default() };
        self.map.lock().insert(job.id.clone(), job.clone());
        job
    }
    fn set(&self, id: &str, state: &'static str, message: String, log: Option<String>) {
        if let Some(j) = self.map.lock().get_mut(id) {
            j.state = state;
            j.message = message;
            if let Some(l) = log {
                j.log = l;
            }
            if state == "done" || state == "failed" {
                j.finished_at = now_ms();
            }
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

fn plain_name(s: &str) -> bool {
    !(s.is_empty() || s == "." || s == ".." || s.len() > 255 || s.contains(['/', '\\']) || s.contains(".."))
}

fn is_video(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "mkv" | "mp4" | "ts" | "m4v" | "mov" | "webm"))
}

fn mtime_ms(p: &Path) -> i64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Lexical clean-up of a path ("a/./b/../c" → "a/c"), without touching the disk.
fn normal(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn absolute(p: &Path) -> PathBuf {
    normal(&std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()))
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

/// Files below `dir`, as (path, name relative to dir with '/').
fn walk(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                let rel = p.strip_prefix(dir).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
                out.push((p, rel));
            }
        }
    }
    out
}

fn folder_name(format: &str, username: &str, site_slug: &str) -> String {
    format.replace("{model}", username).replace("{site}", site_slug)
}

/// What the handlers need from the manager, taken once per request.
struct Ctx {
    downloads: PathBuf,
    ffmpeg: PathBuf,
    folder_format: String,
    bots: Vec<BotState>,
}

impl Ctx {
    fn new(st: &AppState) -> Self {
        let cfg = st.ctl.config();
        Self { downloads: absolute(&cfg.downloads_dir), ffmpeg: cfg.ffmpeg_path, folder_format: cfg.folder_format, bots: st.ctl.snapshot().bots }
    }

    /// downloads/, and every "unprocessed*" folder next to or inside it
    /// (people keep several: unprocessed, unprocessed-1, ...).
    fn roots(&self) -> Vec<(&'static str, PathBuf)> {
        let mut out = vec![("downloads", self.downloads.clone())];
        let mut scan = |parent: &Path| {
            let Ok(rd) = std::fs::read_dir(parent) else { return };
            let mut found: Vec<PathBuf> = rd
                .flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter(|e| e.file_name().to_string_lossy().to_lowercase().starts_with("unprocessed"))
                .map(|e| absolute(&e.path()))
                .collect();
            found.sort();
            for f in found {
                if !out.iter().any(|(_, p)| same_path(p, &f)) {
                    out.push(("unprocessed", f));
                }
            }
        };
        if let Some(parent) = self.downloads.parent() {
            scan(parent);
        }
        scan(&self.downloads);
        out
    }

    fn resolve_root(&self, root: &str) -> Option<PathBuf> {
        if root.is_empty() {
            return None;
        }
        let want = absolute(Path::new(root));
        self.roots().into_iter().map(|(_, p)| p).find(|p| same_path(p, &want))
    }

    fn bot_for(&self, folder: &str) -> Option<&BotState> {
        self.bots.iter().find(|b| folder_name(&self.folder_format, &b.username, &b.site_slug) == folder)
    }

    /// An existing folder directly below a known root.
    fn dir(&self, root: &str, folder: &str) -> Result<PathBuf, Response> {
        if !plain_name(folder) {
            return Err(bad("Bad folder name"));
        }
        let root = self.resolve_root(root).ok_or_else(|| fail(StatusCode::NOT_FOUND, "Unknown root"))?;
        let dir = root.join(folder);
        if !dir.is_dir() {
            return Err(fail(StatusCode::NOT_FOUND, "Folder not found"));
        }
        Ok(dir)
    }
}

/// A file below `dir` named by a relative path from the client.
fn file_in(dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains("..") || rel.starts_with(['/', '\\']) || rel.contains(':') {
        return None;
    }
    let p = normal(&dir.join(rel));
    (p.starts_with(dir) && p.is_file()).then_some(p)
}

/// The file a recording bot is writing: the newest one in its folder.
fn busy_file(dir: &Path) -> Option<(PathBuf, String)> {
    walk(dir).into_iter().max_by_key(|(p, _)| mtime_ms(p))
}

async fn blocking<F: FnOnce() -> Response + Send + 'static>(f: F) -> Response {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

// ── GET /api/files/roots ─────────────────────────────────────────────

pub async fn roots(State(st): State<AppState>) -> Response {
    let ctx = Ctx::new(&st);
    blocking(move || {
        let mut roots_j = Vec::new();
        let mut folders = Vec::new();
        for (kind, root) in ctx.roots() {
            let exists = root.exists();
            roots_j.push(json!({ "kind": kind, "path": root, "exists": exists }));
            let Ok(rd) = std::fs::read_dir(&root) else { continue };
            for e in rd.flatten() {
                if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                // an unprocessed root inside downloads/ is a root, not a model folder
                if kind == "downloads" && name.to_lowercase().starts_with("unprocessed") {
                    continue;
                }
                let (mut files, mut bytes, mut newest) = (0u64, 0u64, 0i64);
                for (p, _) in walk(&e.path()) {
                    files += 1;
                    bytes += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    newest = newest.max(mtime_ms(&p));
                }
                let mut j = json!({ "root": root, "kind": kind, "name": name, "files": files, "bytes": bytes, "newest": newest });
                if let Some(b) = ctx.bot_for(&name) {
                    j["bot"] = json!({ "username": b.username, "site": b.site_slug, "recording": b.recording, "running": b.running });
                }
                folders.push(j);
            }
        }
        reply(json!({ "roots": roots_j, "folders": folders }))
    })
    .await
}

// ── GET /api/files?root=&folder= ─────────────────────────────────────

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    root: String,
    #[serde(default)]
    folder: String,
}

pub async fn list(State(st): State<AppState>, Query(q): Query<ListQuery>) -> Response {
    if q.root.is_empty() || q.folder.is_empty() {
        return bad("root and folder are required");
    }
    let ctx = Ctx::new(&st);
    blocking(move || {
        let dir = match ctx.dir(&q.root, &q.folder) {
            Ok(d) => d,
            Err(r) => return r,
        };
        let mut files: Vec<(i64, Value)> = walk(&dir)
            .into_iter()
            .map(|(p, rel)| {
                let m = mtime_ms(&p);
                (m, json!({ "name": rel, "bytes": std::fs::metadata(&p).map(|x| x.len()).unwrap_or(0), "mtime": m, "video": is_video(&p) }))
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));
        let mut j = json!({ "root": dir.parent(), "folder": q.folder, "files": files.into_iter().map(|f| f.1).collect::<Vec<_>>() });
        if let Some(b) = ctx.bot_for(&q.folder) {
            j["bot"] = json!({ "username": b.username, "site": b.site_slug, "recording": b.recording });
        }
        reply(j)
    })
    .await
}

// ── GET /api/files/download ──────────────────────────────────────────

#[derive(Deserialize)]
pub struct DownloadQuery {
    #[serde(default)]
    root: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    file: String,
    dl: Option<String>,
}

/// Serves one recording. Range requests work, so a browser can play and
/// seek the file.
pub async fn download(State(st): State<AppState>, Query(q): Query<DownloadQuery>, req: Request) -> Response {
    let ctx = Ctx::new(&st);
    let dir = match ctx.dir(&q.root, &q.folder) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let Some(path) = file_in(&dir, &q.file) else { return fail(StatusCode::NOT_FOUND, "File not found") };
    let mut res = match tower_http::services::ServeFile::new(&path).oneshot(req).await {
        Ok(r) => r.into_response(),
        Err(never) => match never {},
    };
    if q.dl.is_some() {
        let name: String = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let safe: String = name.chars().map(|c| if c.is_ascii() && c != '"' && c != '\\' && !c.is_ascii_control() { c } else { '_' }).collect();
        if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")) {
            res.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    res
}

// ── POST /api/files/delete ───────────────────────────────────────────

#[derive(Deserialize)]
pub struct DeleteBody {
    #[serde(default)]
    root: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    files: Vec<Value>,
}

pub async fn delete(State(st): State<AppState>, body: Option<Js<DeleteBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    let ctx = Ctx::new(&st);
    blocking(move || {
        let dir = match ctx.dir(&b.root, &b.folder) {
            Ok(d) => d,
            Err(r) => return r,
        };
        // a file being written right now is left alone
        let busy = if ctx.bot_for(&b.folder).is_some_and(|bot| bot.recording) { busy_file(&dir).map(|(p, _)| p) } else { None };
        let (mut deleted, mut skipped, mut freed) = (Vec::new(), Vec::new(), 0u64);
        for item in &b.files {
            let Some(rel) = item.as_str() else { continue };
            let Some(p) = file_in(&dir, rel) else {
                skipped.push(json!({ "name": rel, "reason": "not found" }));
                continue;
            };
            if busy.as_deref() == Some(p.as_path()) {
                skipped.push(json!({ "name": rel, "reason": "being recorded" }));
                continue;
            }
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            match std::fs::remove_file(&p) {
                Ok(()) => {
                    freed += size;
                    deleted.push(rel.to_string());
                }
                Err(e) => skipped.push(json!({ "name": rel, "reason": e.to_string() })),
            }
        }
        tracing::info!("Web: deleted {} file(s) in {} ({} bytes)", deleted.len(), b.folder, freed);
        reply(json!({ "success": true, "deleted": deleted, "skipped": skipped, "freedBytes": freed }))
    })
    .await
}

// ── POST /api/files/move ─────────────────────────────────────────────

#[derive(Deserialize)]
pub struct MoveBody {
    #[serde(default)]
    root: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    all: bool,
}

fn move_reply(r: Result<String, String>) -> Response {
    match r {
        Ok(m) => reply(json!({ "success": true, "message": m })),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "success": false, "message": e, "error": e }))).into_response(),
    }
}

pub async fn move_folder(State(st): State<AppState>, body: Option<Js<MoveBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    if b.all {
        return move_reply(st.ctl.move_to_unprocessed(None, None).await);
    }
    if !plain_name(&b.folder) {
        return bad("Bad folder name");
    }
    let ctx = Ctx::new(&st);
    if let Some(bot) = ctx.bot_for(&b.folder) {
        return move_reply(st.ctl.move_to_unprocessed(Some(&bot.username), Some(&bot.site_slug)).await);
    }
    // a folder without a bot: move it by hand into the unprocessed dir
    blocking(move || {
        let src = match ctx.dir(&b.root, &b.folder) {
            Ok(d) => d,
            Err(r) => return r,
        };
        // the last existing unprocessed* root wins, else ../unprocessed
        let unprocessed = ctx
            .roots()
            .into_iter()
            .filter(|(k, _)| *k == "unprocessed")
            .map(|(_, p)| p)
            .last()
            .unwrap_or_else(|| ctx.downloads.parent().unwrap_or(&ctx.downloads).join("unprocessed"));
        if let Err(e) = std::fs::create_dir_all(&unprocessed) {
            return fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Move failed: {e}"));
        }
        let dest = unprocessed.join(&b.folder);
        if same_path(&dest, &src) {
            return bad("Already in unprocessed");
        }
        if !dest.exists() {
            if let Err(e) = std::fs::rename(&src, &dest) {
                return fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Move failed: {e}"));
            }
        } else {
            let Ok(rd) = std::fs::read_dir(&src) else { return fail(StatusCode::INTERNAL_SERVER_ERROR, "Move failed: cannot read the folder") };
            for e in rd.flatten() {
                let p = e.path();
                if !p.is_file() {
                    continue;
                }
                let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let ext = p.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
                let mut to = dest.join(e.file_name());
                let mut n = 1;
                while to.exists() {
                    to = dest.join(format!("{stem}_{n}{ext}"));
                    n += 1;
                }
                let _ = std::fs::rename(&p, &to);
            }
            let _ = std::fs::remove_dir(&src);
        }
        reply(json!({ "success": true, "message": format!("Moved to {}", dest.display()) }))
    })
    .await
}

// ── jobs: merge and StripHelper ──────────────────────────────────────

/// Runs a command without a console window; returns the exit code (-1 if
/// it could not start) and the last 4000 bytes of its output.
async fn run_capture(program: &Path, args: &[String]) -> (i32, String) {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    match cmd.output().await {
        Ok(out) => {
            let mut all = out.stdout;
            all.extend_from_slice(&out.stderr);
            let start = all.len().saturating_sub(4000);
            (out.status.code().unwrap_or(1), String::from_utf8_lossy(&all[start..]).into_owned())
        }
        Err(e) => (-1, e.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeBody {
    #[serde(default)]
    root: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    files: Vec<Value>,
    #[serde(default)]
    output: String,
    #[serde(default)]
    delete_sources: bool,
}

pub async fn merge(State(st): State<AppState>, body: Option<Js<MergeBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    let ctx = Ctx::new(&st);
    let dir = match ctx.dir(&b.root, &b.folder) {
        Ok(d) => d,
        Err(r) => return r,
    };
    // inputs: the given list, or every video in the folder, oldest first
    let mut inputs: Vec<PathBuf> = if !b.files.is_empty() {
        b.files.iter().filter_map(Value::as_str).filter_map(|rel| file_in(&dir, rel)).filter(|p| is_video(p)).collect()
    } else {
        let mut v: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|rd| rd.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        v.retain(|p| p.is_file() && is_video(p) && !p.file_name().is_some_and(|n| n.to_string_lossy().contains("_merged_")));
        v.sort_by_key(|p| mtime_ms(p));
        v
    };
    if inputs.len() < 2 {
        return bad("Need at least two video files to merge");
    }
    if ctx.bot_for(&b.folder).is_some_and(|bot| bot.recording) {
        // never merge the file still being written
        if let Some((newest, _)) = busy_file(&dir) {
            inputs.retain(|p| *p != newest);
        }
        if inputs.len() < 2 {
            return bad("Only the file being recorded is left; stop the recording first");
        }
    }
    let ext = inputs[0].extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut out_name = if plain_name(&b.output) { b.output.clone() } else { format!("{}_merged_{}{ext}", b.folder, now_stamp()) };
    if Path::new(&out_name).extension().is_none() {
        out_name.push_str(&ext);
    }
    let out_path = dir.join(&out_name);
    if out_path.exists() {
        return bad(format!("Output already exists: {out_name}"));
    }

    let names = inputs.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
    let job = st.jobs.add("merge", b.folder.clone(), out_name.clone(), names);
    let (jobs, id, ffmpeg, delete_sources) = (st.jobs.clone(), job.id.clone(), ctx.ffmpeg.clone(), b.delete_sources);
    tokio::spawn(async move {
        jobs.set(&id, "running", format!("Merging {} files", inputs.len()), None);
        let list = dir.join(format!(".merge-{id}.txt"));
        let text: String = inputs.iter().map(|p| format!("file '{}'\n", p.to_string_lossy().replace('\'', "'\\''"))).collect();
        if let Err(e) = tokio::fs::write(&list, text).await {
            jobs.set(&id, "failed", format!("Could not write the file list: {e}"), None);
            return;
        }
        let args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]
            .iter()
            .map(|s| s.to_string())
            .chain([list.to_string_lossy().into_owned()])
            .chain(["-c", "copy", "-fflags", "+genpts", "-map", "0"].iter().map(|s| s.to_string()))
            .chain([out_path.to_string_lossy().into_owned()])
            .collect();
        let (code, tail) = run_capture(&ffmpeg, &args).await;
        let _ = tokio::fs::remove_file(&list).await;
        let size = tokio::fs::metadata(&out_path).await.map(|m| m.len()).unwrap_or(0);
        if code != 0 || size == 0 {
            let _ = tokio::fs::remove_file(&out_path).await;
            let msg = if code == -1 { format!("Could not start ffmpeg ({})", ffmpeg.display()) } else { format!("ffmpeg exited with code {code}") };
            tracing::warn!("Web merge {id} failed: {tail}");
            jobs.set(&id, "failed", msg, Some(tail));
            return;
        }
        if let Some(j) = jobs.map.lock().get_mut(&id) {
            j.output_bytes = size;
        }
        let mut removed = 0;
        if delete_sources {
            for p in &inputs {
                if tokio::fs::remove_file(p).await.is_ok() {
                    removed += 1;
                }
            }
        }
        let extra = if delete_sources { format!(", {removed} source files removed") } else { String::new() };
        tracing::info!("Web merge {id} done: {}", out_path.display());
        jobs.set(&id, "done", format!("Merged into {out_name}{extra}"), Some(tail));
    });
    (StatusCode::ACCEPTED, Json(json!({ "success": true, "job": job.json() }))).into_response()
}

/// StripHelper: next to this executable, in tools/, in the working
/// directory, or wherever STRMNTR_STRIPHELPER points.
fn find_strip_helper() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "StripHelper.exe" } else { "StripHelper" };
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("STRMNTR_STRIPHELPER") {
        cands.push(p.into());
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        cands.extend([dir.join(exe), dir.join("tools").join(exe), dir.join("tools").join("StripHelper").join(exe)]);
    }
    if let Ok(cwd) = std::env::current_dir() {
        cands.extend([cwd.join(exe), cwd.join("tools").join(exe)]);
    }
    cands.into_iter().find(|c| c.is_file())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessBody {
    #[serde(default)]
    root: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    threads: u32,
    thumbnails: Option<bool>,
    repair_pts: Option<bool>,
    delete_ts: Option<bool>,
}

pub async fn process(State(st): State<AppState>, body: Option<Js<ProcessBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    let Some(tool) = find_strip_helper() else {
        return fail(StatusCode::NOT_IMPLEMENTED, "StripHelper not found next to StreaMonitor (or set STRMNTR_STRIPHELPER)");
    };
    let ctx = Ctx::new(&st);
    let (targets, label): (Vec<PathBuf>, String) = if b.all {
        let t: Vec<PathBuf> = ctx.roots().into_iter().filter(|(k, p)| *k == "unprocessed" && p.is_dir()).map(|(_, p)| p).collect();
        if t.is_empty() {
            return fail(StatusCode::NOT_FOUND, "No unprocessed folder exists yet");
        }
        (t, "all unprocessed".into())
    } else {
        let dir = match ctx.dir(&b.root, &b.folder) {
            Ok(d) => d,
            Err(r) => return r,
        };
        if ctx.bot_for(&b.folder).is_some_and(|bot| bot.recording) {
            return bad("This room is being recorded; move it to unprocessed first");
        }
        (vec![dir], b.folder.clone())
    };
    let mut args: Vec<String> = vec!["--background".into()];
    if b.threads > 0 {
        args.extend(["--threads".to_string(), b.threads.min(32).to_string()]);
    }
    let mut flag = |v: Option<bool>, on: &str, off: &str| {
        if let Some(v) = v {
            args.push(if v { on } else { off }.to_string());
        }
    };
    flag(b.thumbnails, "--thumbnails", "--no-thumbnails");
    flag(b.repair_pts, "--repair-pts", "--no-repair-pts");
    flag(b.delete_ts, "--delete-ts", "--no-delete-ts");

    let tool_name = tool.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let job = st.jobs.add("process", label, tool_name, targets.iter().map(|t| t.to_string_lossy().into_owned()).collect());
    let (jobs, id) = (st.jobs.clone(), job.id.clone());
    tokio::spawn(async move {
        let (mut failed, mut log) = (0, String::new());
        for (i, t) in targets.iter().enumerate() {
            let name = t.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            jobs.set(&id, "running", format!("StripHelper on {name} ({}/{})", i + 1, targets.len()), None);
            let mut a = args.clone();
            a.push(t.to_string_lossy().into_owned());
            let (code, _) = run_capture(&tool, &a).await;
            log.push_str(&format!("{name}: exit {code}\n"));
            if code != 0 {
                failed += 1;
            }
        }
        let n = targets.len();
        tracing::info!("Web process job {id} finished ({failed} failed)");
        if failed > 0 {
            jobs.set(&id, "failed", format!("{failed} of {n} folder(s) failed"), Some(log));
        } else {
            jobs.set(&id, "done", format!("StripHelper finished {n} folder(s)"), Some(log));
        }
    });
    (StatusCode::ACCEPTED, Json(json!({ "success": true, "job": job.json() }))).into_response()
}

pub async fn jobs(State(st): State<AppState>) -> Response {
    let arr: Vec<Value> = st.jobs.map.lock().values().map(Job::json).collect();
    Json(arr).into_response()
}

pub async fn job(State(st): State<AppState>, UrlPath(id): UrlPath<String>) -> Response {
    match st.jobs.map.lock().get(&id) {
        Some(j) => reply(j.json()),
        None => fail(StatusCode::NOT_FOUND, "Job not found"),
    }
}
