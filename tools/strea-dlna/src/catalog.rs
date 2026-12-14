//! What a player sees when it browses the server.
//!
//! The [`Catalog`] is built from the library index and the folder roles:
//! every physical file becomes one [`Video`] no matter how many shared folders
//! reach it (symlink views, hard-linked favourites), with its model, date and
//! format. On top of that sit two layouts:
//!
//! * [`Layout::Folders`]: "Live recordings" plus the shared folders as they are;
//! * [`Layout::Curated`]: Live now / Recent / Models / Favorites / VR / Mobile /
//!   Normal / Pipeline / Folders.
//!
//! Virtual containers have ids starting with `!` (never a valid base64url
//! path id); videos keep the id of their file, so media URLs do not depend on
//! where in the tree a video was found. Recordings in progress are listed
//! under "Live" only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime};

use crate::config::{norm, Layout, Role, TitleStyle};
use crate::didl::{self, LIVE_MARK};
use crate::library::{self, Child, FileEntry, Library, ROOT_ID};
use crate::live::split_site_tag;
use crate::mkv_meta::MkvInfo;
use crate::roles::ViewKind;

pub const LIVE: &str = "!live";
pub const RECENT: &str = "!recent";
pub const MODELS: &str = "!models";
pub const FAVORITES: &str = "!fav";
pub const VR: &str = "!k/vr";
pub const MOBILE: &str = "!k/mobile";
pub const NORMAL: &str = "!k/normal";
pub const PIPELINE: &str = "!pipe";
pub const FOLDERS: &str = "!folders";
const RECENT_DAYS: i64 = 7;

/// One indexed path to a video, with the role of the folder it was found in.
#[derive(Debug, Clone)]
pub struct Source {
    pub folder: PathBuf,
    pub role: Role,
    pub view: ViewKind,
    pub file: FileEntry,
}

/// One physical video file.
#[derive(Debug, Clone)]
pub struct Video {
    /// The path it is served from (the real file when that is shared).
    pub file: FileEntry,
    /// "" when the folder layout does not name a model (movies).
    pub model: String,
    pub when: NaiveDateTime,
    pub vr: bool,
    pub mobile: bool,
    pub favorite: bool,
    /// How many shared paths lead to this file.
    pub paths: usize,
}

#[derive(Debug, Clone)]
pub struct Root {
    pub path: PathBuf,
    pub role: Role,
    pub items: usize,
}

/// A recording in progress.
#[derive(Debug, Clone)]
pub struct LiveEntry {
    pub file: FileEntry,
    pub model: String,
}

#[derive(Debug, Clone)]
struct Model {
    key: String,
    name: String,
    /// Indexes into `videos`, newest first.
    videos: Vec<usize>,
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub layout: Layout,
    pub emoji: bool,
    pub titles: TitleStyle,
    /// Show the live container even while nothing is recording.
    pub always_live: bool,
}

/// An entry of a container listing.
#[derive(Debug, Clone)]
pub enum Node {
    Container { id: String, title: String, count: usize },
    Video { file: FileEntry, live: bool },
}

pub struct Catalog {
    opts: Options,
    /// Newest first.
    videos: Vec<Video>,
    by_real: HashMap<String, usize>,
    /// A-Z.
    models: Vec<Model>,
    roots: Vec<Root>,
    live: Vec<LiveEntry>,
    now: NaiveDateTime,
}

fn b64(s: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s.as_bytes())
}

fn unb64(s: &str) -> Option<String> {
    String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).ok()?).ok()
}

fn model_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// A date written in a file name: "24-11-2026", "2026-02-6", "2026_11_27 21-04".
pub fn name_date(stem: &str) -> Option<NaiveDate> {
    let nums: Vec<&str> = stem.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).take(3).collect();
    let [a, b, c] = nums[..] else { return None };
    let n = |s: &str| s.parse::<u32>().ok();
    let (y, m, d) = if a.len() == 4 {
        (n(a)?, n(b)?, n(c)?)
    } else if c.len() == 4 {
        (n(c)?, n(b)?, n(a)?)
    } else {
        return None;
    };
    if !(1990..=2100).contains(&y) {
        return None;
    }
    NaiveDate::from_ymd_opt(y as i32, m, d)
}

fn local(t: std::time::SystemTime) -> NaiveDateTime {
    chrono::DateTime::<chrono::Local>::from(t).naive_local()
}

/// When a video was recorded: a date in its name, else the
/// `<year>\<Month>\<day>` layout, else the file time.
pub fn video_date(path: &str, mtime: NaiveDateTime) -> NaiveDateTime {
    match name_date(didl::file_stem(path)) {
        Some(d) => d.and_time(mtime.time()),
        None => {
            let d = didl::recording_date(path, mtime);
            // "<year>\Unknown\2.mkv": the month is not known, the year is. A file
            // time from a later copy must not put the video among the new ones.
            let year = path.split(['\\', '/']).rev().skip(1).find_map(|p| p.parse::<i32>().ok().filter(|y| p.len() == 4 && (1990..=2100).contains(y)));
            match year {
                Some(y) if d == mtime && y != mtime.date().year() => NaiveDate::from_ymd_opt(y, 1, 1).map_or(d, |day| day.and_time(mtime.time())),
                _ => d,
            }
        }
    }
}

/// The model a path belongs to, from the layout of its shared folder.
pub fn model_of(src: &Source) -> String {
    let path = Path::new(&src.file.path);
    let first = path.strip_prefix(&src.folder).ok().and_then(|rel| {
        let mut comps = rel.components();
        let first = comps.next()?;
        comps.next().map(|_| first.as_os_str().to_string_lossy().into_owned()) // a directory, not the file itself
    });
    let tagged = |name: &str| split_site_tag(name).map(|(m, _)| m.to_owned());
    match (src.role, first) {
        (Role::Master | Role::View | Role::Favorites, Some(dir)) => tagged(&dir).unwrap_or(dir),
        // favourites linked flat: "<model> - <file>"
        (Role::Favorites, None) => src.file.name.split_once(" - ").map(|(m, _)| m.trim().to_owned()).unwrap_or_default(),
        (_, Some(dir)) => tagged(&dir).or_else(|| crate::live::model_from_path(path).map(|(m, _)| m)).unwrap_or_default(),
        _ => String::new(),
    }
}

fn has_component(path: &str, name: &str) -> bool {
    path.split(['\\', '/']).any(|c| c.eq_ignore_ascii_case(name))
}

fn rank(role: Role) -> u8 {
    match role {
        Role::Master => 0,
        Role::Downloads => 1,
        Role::Pipeline => 2,
        Role::Plain => 3,
        Role::Favorites => 4,
        Role::View => 5,
    }
}

/// "42m", "1h05m".
pub fn short_duration(sec: f64) -> Option<String> {
    if !(sec >= 30.0) {
        return None;
    }
    let m = (sec / 60.0).round() as u64;
    Some(if m >= 60 { format!("{}h{:02}m", m / 60, m % 60) } else { format!("{m}m") })
}

impl Catalog {
    /// `identity`: physical identity of a path (hard-link detection); only
    /// asked for files that share size and time with another one.
    pub fn build(opts: Options, sources: Vec<Source>, roots: Vec<Root>, live: Vec<LiveEntry>, identity: &dyn Fn(&str) -> Option<(u32, u64)>, now: NaiveDateTime) -> Catalog {
        Catalog::build_aliased(opts, &|_| None, sources, roots, live, identity, now)
    }

    /// `main_name`: the main name of a model when the given one is an alias
    /// (Sorter's aliases), so all of a model's names list as one model.
    pub fn build_aliased(
        opts: Options,
        main_name: &dyn Fn(&str) -> Option<String>,
        sources: Vec<Source>,
        roots: Vec<Root>,
        mut live: Vec<LiveEntry>,
        identity: &dyn Fn(&str) -> Option<(u32, u64)>,
        now: NaiveDateTime,
    ) -> Catalog {
        let canonical = |m: String| if m.is_empty() { m } else { main_name(&m).unwrap_or(m) };
        for l in &mut live {
            l.model = canonical(std::mem::take(&mut l.model));
        }
        struct Acc {
            best: Source,
            best_score: (bool, u8),
            vr: bool,
            mobile: bool,
            favorite: bool,
            paths: usize,
        }
        let live_set: Vec<String> = live.iter().map(|l| norm(&l.file.real)).collect();
        let mut order: Vec<String> = Vec::new();
        let mut acc: HashMap<String, Acc> = HashMap::new();
        for src in sources {
            let key = norm(&src.file.real);
            if live_set.contains(&key) {
                continue;
            }
            let vr = (src.role == Role::View && src.view == ViewKind::Vr) || has_component(&src.file.path, "VR");
            let mobile = (src.role == Role::View && src.view == ViewKind::Mobile) || has_component(&src.file.path, "Mobile");
            let favorite = src.role == Role::Favorites;
            // the real file beats a link to it; then the folder role decides
            let score = (norm(&src.file.path) != key, rank(src.role));
            match acc.get_mut(&key) {
                Some(a) => {
                    a.vr |= vr;
                    a.mobile |= mobile;
                    a.favorite |= favorite;
                    a.paths += 1;
                    if score < a.best_score {
                        a.best = src;
                        a.best_score = score;
                    }
                }
                None => {
                    order.push(key.clone());
                    acc.insert(key, Acc { best: src, best_score: score, vr, mobile, favorite, paths: 1 });
                }
            }
        }
        // hard links: same size and time, then the same physical file
        let mut by_stamp: HashMap<(u64, std::time::SystemTime), Vec<String>> = HashMap::new();
        for key in &order {
            let f = &acc[key].best.file;
            if f.size > 0 {
                by_stamp.entry((f.size, f.mtime)).or_default().push(key.clone());
            }
        }
        for keys in by_stamp.into_values().filter(|k| k.len() > 1) {
            let mut seen: Vec<((u32, u64), String)> = Vec::new();
            for key in keys {
                let Some(id) = identity(&acc[&key].best.file.real) else { continue };
                match seen.iter().find(|(i, _)| *i == id) {
                    Some((_, first)) => {
                        let dup = acc.remove(&key).expect("key from order");
                        let a = acc.get_mut(first).expect("first is kept");
                        a.vr |= dup.vr;
                        a.mobile |= dup.mobile;
                        a.favorite |= dup.favorite;
                        a.paths += dup.paths;
                        if dup.best_score < a.best_score {
                            a.best = dup.best;
                            a.best_score = dup.best_score;
                        }
                    }
                    None => seen.push((id, key)),
                }
            }
        }
        let mut videos: Vec<Video> = order
            .iter()
            .filter_map(|k| acc.remove(k))
            .map(|a| {
                let model = canonical(model_of(&a.best));
                let when = video_date(&a.best.file.path, local(a.best.file.mtime));
                Video { file: a.best.file, model, when, vr: a.vr, mobile: a.mobile, favorite: a.favorite, paths: a.paths }
            })
            .collect();
        videos.sort_by(|a, b| b.when.cmp(&a.when).then_with(|| a.file.path.cmp(&b.file.path)));

        let mut by_real = HashMap::with_capacity(videos.len());
        let mut models: Vec<Model> = Vec::new();
        let mut model_idx: HashMap<String, usize> = HashMap::new();
        for (i, v) in videos.iter().enumerate() {
            by_real.insert(norm(&v.file.real), i);
            if v.model.is_empty() {
                continue;
            }
            let key = model_key(&v.model);
            let m = *model_idx.entry(key.clone()).or_insert_with(|| {
                models.push(Model { key, name: v.model.clone(), videos: Vec::new() });
                models.len() - 1
            });
            models[m].videos.push(i);
        }
        models.sort_by(|a, b| a.key.cmp(&b.key));
        live.sort_by(|a, b| model_key(&a.model).cmp(&model_key(&b.model)).then_with(|| a.file.path.cmp(&b.file.path)));
        Catalog { opts, videos, by_real, models, roots, live, now }
    }

    pub fn videos(&self) -> &[Video] {
        &self.videos
    }

    pub fn live(&self) -> &[LiveEntry] {
        &self.live
    }

    pub fn roots(&self) -> &[Root] {
        &self.roots
    }

    pub fn model_count(&self) -> usize {
        self.models.len()
    }

    /// The video a path (link or real file) belongs to.
    pub fn video_for(&self, real: &str) -> Option<&Video> {
        self.by_real.get(&norm(real)).map(|i| &self.videos[*i])
    }

    fn label(&self, id: &str) -> String {
        let (symbol, text) = match id {
            LIVE if self.opts.layout == Layout::Folders => ("●", "Live recordings"),
            LIVE => ("●", "Live now"),
            RECENT => ("🆕", "Recent"),
            MODELS => ("👤", "Models"),
            FAVORITES => ("⭐", "Favorites"),
            VR => ("🥽", "VR"),
            MOBILE => ("📱", "Mobile"),
            NORMAL => ("🖥", "Normal"),
            PIPELINE => ("🛠", "Pipeline"),
            FOLDERS => ("📁", "Folders"),
            _ => ("", id),
        };
        if self.opts.emoji && !symbol.is_empty() {
            format!("{symbol} {text}")
        } else {
            text.to_owned()
        }
    }

    fn is_kind(&self, kind: &str, v: &Video) -> bool {
        // movies and other files without a model are not part of the views
        !v.model.is_empty()
            && match kind {
                "vr" => v.vr,
                "mobile" => v.mobile && !v.vr,
                _ => !v.vr && !v.mobile,
            }
    }

    fn video_node(&self, i: usize) -> Node {
        Node::Video { file: self.videos[i].file.clone(), live: false }
    }

    fn folder_node(root: &Root) -> Node {
        let path = root.path.to_string_lossy();
        Node::Container { id: library::id_for(&path), title: didl::folder_title(&path).to_owned(), count: root.items }
    }

    fn model(&self, mk: &str) -> Option<&Model> {
        let key = unb64(mk)?;
        self.models.iter().find(|m| m.key == key)
    }

    fn live_of(&self, key: &str) -> Vec<&LiveEntry> {
        self.live.iter().filter(|l| model_key(&l.model) == key).collect()
    }

    fn pipeline_roots(&self) -> impl Iterator<Item = &Root> {
        self.roots.iter().filter(|r| matches!(r.role, Role::Pipeline | Role::Downloads) && r.items > 0)
    }

    fn virtual_children(&self, id: &str) -> Option<Vec<Node>> {
        let container = |id: String, title: String, count: usize| Node::Container { id, title, count };
        let top = |id: &str, count: usize| container(id.to_owned(), self.label(id), count);
        Some(match id {
            ROOT_ID => {
                let mut v = Vec::new();
                if !self.live.is_empty() || self.opts.always_live {
                    v.push(top(LIVE, self.live.len()));
                }
                if self.opts.layout == Layout::Folders {
                    v.extend(self.roots.iter().map(Self::folder_node));
                    return Some(v);
                }
                let recent = self.recent().count();
                let count_kind = |k: &str| self.videos.iter().filter(|x| self.is_kind(k, x)).count();
                let favorites = self.videos.iter().filter(|x| x.favorite).count();
                for (id, n) in [
                    (RECENT, recent),
                    (MODELS, self.models.len()),
                    (FAVORITES, favorites),
                    (VR, count_kind("vr")),
                    (MOBILE, count_kind("mobile")),
                    (NORMAL, count_kind("normal")),
                    (PIPELINE, self.pipeline_roots().count()),
                    (FOLDERS, self.roots.iter().filter(|r| r.items > 0).count()),
                ] {
                    if n > 0 {
                        v.push(top(id, n));
                    }
                }
                v
            }
            LIVE => {
                // one entry per recording; a model with several gets a folder
                let mut v = Vec::new();
                let mut done: Vec<String> = Vec::new();
                for l in &self.live {
                    let key = model_key(&l.model);
                    if done.contains(&key) {
                        continue;
                    }
                    let same = self.live_of(&key);
                    if key.is_empty() || same.len() == 1 {
                        v.extend(same.iter().map(|l| Node::Video { file: l.file.clone(), live: true }));
                    } else {
                        v.push(container(format!("{LIVE}/{}", b64(&key)), l.model.clone(), same.len()));
                    }
                    done.push(key);
                }
                v
            }
            RECENT => self.recent().map(|i| self.video_node(i)).collect(),
            MODELS => self.models.iter().map(|m| container(format!("!m/{}", b64(&m.key)), m.name.clone(), m.videos.len())).collect(),
            FAVORITES => (0..self.videos.len()).filter(|i| self.videos[*i].favorite).map(|i| self.video_node(i)).collect(),
            VR | MOBILE | NORMAL => {
                let kind = &id[3..];
                self.models
                    .iter()
                    .filter_map(|m| {
                        let n = m.videos.iter().filter(|i| self.is_kind(kind, &self.videos[**i])).count();
                        (n > 0).then(|| container(format!("{id}/{}", b64(&m.key)), m.name.clone(), n))
                    })
                    .collect()
            }
            PIPELINE => self.pipeline_roots().map(Self::folder_node).collect(),
            FOLDERS => self.roots.iter().filter(|r| r.items > 0).map(Self::folder_node).collect(),
            _ => {
                if let Some(mk) = id.strip_prefix("!live/") {
                    let key = unb64(mk)?;
                    return Some(self.live_of(&key).into_iter().map(|l| Node::Video { file: l.file.clone(), live: true }).collect());
                }
                if let Some(rest) = id.strip_prefix("!k/") {
                    let (kind, mk) = rest.split_once('/')?;
                    let m = self.model(mk)?;
                    return Some(m.videos.iter().filter(|i| self.is_kind(kind, &self.videos[**i])).map(|i| self.video_node(*i)).collect());
                }
                let rest = id.strip_prefix("!m/")?;
                match rest.split_once('/') {
                    None => {
                        let m = self.model(rest)?;
                        let sub = |name: &str, title: &str, n: usize| container(format!("{id}/{name}"), title.to_owned(), n);
                        let mut v = vec![sub("all", "All", m.videos.len())];
                        for (kind, title) in [("normal", "Normal"), ("mobile", "Mobile"), ("vr", "VR")] {
                            let n = m.videos.iter().filter(|i| self.is_kind(kind, &self.videos[**i])).count();
                            if n > 0 && n < m.videos.len() {
                                v.push(sub(kind, title, n));
                            }
                        }
                        // months, newest first (the videos already are)
                        let mut months: Vec<(String, usize)> = Vec::new();
                        for i in &m.videos {
                            let ym = self.videos[*i].when.format("%Y-%m").to_string();
                            match months.last_mut() {
                                Some((last, n)) if *last == ym => *n += 1,
                                _ => months.push((ym, 1)),
                            }
                        }
                        v.extend(months.into_iter().map(|(ym, n)| sub(&ym, &ym, n)));
                        v
                    }
                    Some((mk, what)) => {
                        let m = self.model(mk)?;
                        let keep = |v: &Video| match what {
                            "all" => true,
                            "normal" | "mobile" | "vr" => self.is_kind(what, v),
                            ym => v.when.format("%Y-%m").to_string() == ym,
                        };
                        m.videos.iter().filter(|i| keep(&self.videos[**i])).map(|i| self.video_node(*i)).collect()
                    }
                }
            }
        })
    }

    fn recent(&self) -> impl Iterator<Item = usize> + '_ {
        let since = self.now - chrono::Duration::days(RECENT_DAYS);
        // tolerate clocks a little ahead; `videos` is sorted newest first
        (0..self.videos.len()).filter(move |i| !self.videos[*i].model.is_empty()).take_while(move |i| self.videos[*i].when >= since)
    }

    /// The children of a container (all of them; the caller pages), or `None`
    /// when there is no such container.
    pub fn children(&self, lib: &Library, id: &str) -> Option<Vec<Node>> {
        if id == ROOT_ID || id.starts_with('!') {
            return self.virtual_children(id);
        }
        let page = lib.browse(id, 0, usize::MAX)?;
        Some(
            page.children
                .into_iter()
                .filter_map(|c| match c {
                    // folders whose videos are all being recorded right now would be empty
                    Child::Dir { items: 0, .. } => None,
                    Child::Dir { path, name, items } => Some(Node::Container { id: library::id_for(&path), title: name, count: items }),
                    Child::File(file) => Some(Node::Video { file, live: false }),
                })
                .collect(),
        )
    }

    /// (title, parent id) of a container.
    pub fn container(&self, lib: &Library, id: &str) -> Option<(String, String)> {
        if !id.starts_with('!') {
            let (title, parent, _) = lib.container(id)?;
            return Some((title, parent));
        }
        let root = || ROOT_ID.to_owned();
        match id {
            LIVE | RECENT | MODELS | FAVORITES | VR | MOBILE | NORMAL | PIPELINE | FOLDERS => return Some((self.label(id), root())),
            _ => {}
        }
        if let Some(mk) = id.strip_prefix("!live/") {
            let key = unb64(mk)?;
            return Some((self.live_of(&key).first().map_or(key.clone(), |l| l.model.clone()), LIVE.to_owned()));
        }
        if let Some(rest) = id.strip_prefix("!k/") {
            let (kind, mk) = rest.split_once('/')?;
            return Some((self.model(mk)?.name.clone(), format!("!k/{kind}")));
        }
        let rest = id.strip_prefix("!m/")?;
        match rest.split_once('/') {
            None => Some((self.model(rest)?.name.clone(), MODELS.to_owned())),
            Some((mk, what)) => {
                self.model(mk)?;
                let title = match what {
                    "all" => "All",
                    "normal" => "Normal",
                    "mobile" => "Mobile",
                    "vr" => "VR",
                    ym => ym,
                };
                Some((title.to_owned(), format!("!m/{mk}")))
            }
        }
    }

    /// The live container a recording is listed in, if it is one.
    pub fn live_parent(&self, real: &str) -> Option<String> {
        let n = norm(real);
        let l = self.live.iter().find(|l| norm(&l.file.real) == n)?;
        let key = model_key(&l.model);
        Some(if key.is_empty() || self.live_of(&key).len() == 1 { LIVE.to_owned() } else { format!("{LIVE}/{}", b64(&key)) })
    }

    /// The name a player shows for a video.
    pub fn title(&self, f: &FileEntry, info: &MkvInfo, live: bool) -> String {
        let stem = didl::file_stem(&f.path);
        if live {
            let n = norm(&f.real);
            let model = self.live.iter().find(|l| norm(&l.file.real) == n).map_or("", |l| l.model.as_str());
            return if model.is_empty() { format!("{LIVE_MARK}{stem}") } else { format!("{LIVE_MARK}{model} · {stem}") };
        }
        let Some(v) = self.video_for(&f.real).filter(|v| self.opts.titles == TitleStyle::Friendly && !v.model.is_empty()) else {
            return stem.to_owned();
        };
        let mut parts = vec![v.model.clone()];
        // the time of day is the file time: only meaningful with a real date
        parts.push(if v.when.time() == NaiveTime::MIN { v.when.format("%Y-%m-%d").to_string() } else { v.when.format("%Y-%m-%d %H:%M").to_string() });
        parts.extend(short_duration(info.duration_sec));
        if info.height > 0 {
            parts.push(format!("{}p", info.height.min(info.width.max(1))));
        }
        if v.vr {
            parts.push("VR".into());
        } else if v.mobile {
            parts.push("Mobile".into());
        }
        parts.join(" · ")
    }
}

/// Year and month of a date as the model sub-folders name them.
pub fn year_month(d: NaiveDateTime) -> String {
    format!("{:04}-{:02}", d.year(), d.month())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn entry(path: &str, real: &str, size: u64, mtime: SystemTime) -> FileEntry {
        FileEntry { name: didl::file_name(path).to_owned(), path: path.to_owned(), real: real.to_owned(), size, mtime, created: None }
    }

    fn src(folder: &str, role: Role, view: ViewKind, path: &str, real: &str, size: u64) -> Source {
        Source { folder: folder.into(), role, view, file: entry(path, real, size, UNIX_EPOCH + Duration::from_secs(1_800_000_000 + size)) }
    }

    fn now() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 28).unwrap().and_hms_opt(12, 0, 0).unwrap()
    }

    fn opts(layout: Layout) -> Options {
        Options { layout, emoji: false, titles: TitleStyle::Friendly, always_live: false }
    }

    fn titles(nodes: &[Node]) -> Vec<String> {
        nodes
            .iter()
            .map(|n| match n {
                Node::Container { title, count, .. } => format!("[{title}:{count}]"),
                Node::Video { file, live } => format!("{}{}", if *live { "LIVE " } else { "" }, file.path),
            })
            .collect()
    }

    fn id_of(nodes: &[Node], title: &str) -> String {
        nodes.iter().find_map(|n| matches!(n, Node::Container { title: t, .. } if t == title).then(|| if let Node::Container { id, .. } = n { id.clone() } else { unreachable!() })).unwrap_or_else(|| panic!("no container {title}"))
    }

    /// The user's layout in miniature: a master library, symlink views, a
    /// favourite, a pipeline folder and a recording in progress.
    fn sample(layout: Layout) -> Catalog {
        let master = r"F:\StripChat";
        let a1 = r"F:\StripChat\Alice\2026\November\NO VR\27.mkv";
        let a2 = r"F:\StripChat\Alice\2026\November\VR\26.mkv";
        let a3 = r"F:\StripChat\Alice\2026\October\NO VR\Mobile\03.mkv";
        let b1 = r"F:\StripChat\Bob\2025\May\NO VR\09.mkv";
        let sources = vec![
            // views first: the master copy must still become the canonical path
            src(r"F:\Stripchat VR", Role::View, ViewKind::Vr, r"F:\Stripchat VR\Alice\2026\November\26.mkv", a2, 20),
            src(r"F:\Stripchat Normal", Role::View, ViewKind::Normal, r"F:\Stripchat Normal\Alice\2026\November\27.mkv", a1, 10),
            src(r"F:\New Videos", Role::View, ViewKind::Other, r"F:\New Videos\Alice\2026\November\27.mkv", a1, 10),
            src(r"F:\Favorites", Role::Favorites, ViewKind::Other, r"F:\Favorites\Bob\2025-05-9.mkv", r"F:\Favorites\Bob\2025-05-9.mkv", 40),
            src(master, Role::Master, ViewKind::Other, a1, a1, 10),
            src(master, Role::Master, ViewKind::Other, a2, a2, 20),
            src(master, Role::Master, ViewKind::Other, a3, a3, 30),
            src(master, Role::Master, ViewKind::Other, b1, b1, 40),
            src(r"C:\SM\unprocessed", Role::Pipeline, ViewKind::Other, r"C:\SM\unprocessed\Carol [SC]\25-11-2026.mkv", r"C:\SM\unprocessed\Carol [SC]\25-11-2026.mkv", 50),
            src(r"C:\SM\downloads", Role::Downloads, ViewKind::Other, r"C:\SM\downloads\Dave [SC]\28-11-2026.mkv", r"C:\SM\downloads\Dave [SC]\28-11-2026.mkv", 60),
            src(r"D:\Movies", Role::Plain, ViewKind::Other, r"D:\Movies\Heat (1995)\Heat.mkv", r"D:\Movies\Heat (1995)\Heat.mkv", 70),
        ];
        let roots = vec![
            Root { path: master.into(), role: Role::Master, items: 4 },
            Root { path: r"C:\SM\unprocessed".into(), role: Role::Pipeline, items: 1 },
            Root { path: r"C:\SM\To Check".into(), role: Role::Pipeline, items: 0 },
            Root { path: r"C:\SM\downloads".into(), role: Role::Downloads, items: 1 },
            Root { path: r"D:\Movies".into(), role: Role::Plain, items: 1 },
        ];
        let live_path = r"C:\SM\downloads\Dave [SC]\28-11-2026.mkv";
        let live = vec![LiveEntry { file: entry(live_path, live_path, 60, UNIX_EPOCH), model: "Dave".into() }];
        // the favourite is a hard link to Bob's video
        let identity = |p: &str| Some(if p.contains("Bob") { (1, 99) } else { (1, p.len() as u64) });
        Catalog::build(opts(layout), sources, roots, live, &identity, now())
    }

    #[test]
    fn dates_in_file_names() {
        let d = |y, m, d| NaiveDate::from_ymd_opt(y, m, d);
        assert_eq!(name_date("24-11-2026"), d(2026, 11, 24));
        assert_eq!(name_date("2026-02-6"), d(2026, 2, 6));
        assert_eq!(name_date("Model_2026_11_27 21-04"), d(2026, 11, 27));
        assert_eq!(name_date("22"), None);
        assert_eq!(name_date("31-02-2026"), None);
        assert_eq!(name_date("clip 1 2 3"), None);
        // the month folder is "Unknown": keep the year of the folder, not of a later copy
        let copied = d(2026, 3, 22).unwrap().and_hms_opt(4, 17, 0).unwrap();
        assert_eq!(video_date(r"F:\Lib\Ann\2023\Unknown\NO VR\2.mkv", copied), d(2023, 1, 1).unwrap().and_hms_opt(4, 17, 0).unwrap());
        assert_eq!(video_date(r"F:\Lib\Ann\2026\Unknown\2.mkv", copied), copied);
        assert_eq!(video_date(r"F:\Lib\Ann\2024\February\NO VR\16.mkv", copied), d(2024, 2, 16).unwrap().and_hms_opt(4, 17, 0).unwrap());
        assert_eq!(short_duration(42.0 * 60.0).as_deref(), Some("42m"));
        assert_eq!(short_duration(3900.0).as_deref(), Some("1h05m"));
        assert_eq!(short_duration(0.0), None);
        assert_eq!(short_duration(f64::NAN), None);
    }

    #[test]
    fn links_collapse_into_one_video_per_physical_file() {
        let c = sample(Layout::Curated);
        // 4 master files (Bob's also reached through a hard-linked favourite),
        // 1 pipeline file, 1 movie; the live one is not a video here
        assert_eq!(c.videos().len(), 6);
        let a1 = c.video_for(r"f:\stripchat\alice\2026\november\no vr\27.mkv").unwrap();
        assert_eq!((a1.paths, a1.file.path.as_str()), (3, r"F:\StripChat\Alice\2026\November\NO VR\27.mkv"));
        assert!(!a1.vr && !a1.mobile && !a1.favorite);
        let a2 = c.video_for(r"F:\StripChat\Alice\2026\November\VR\26.mkv").unwrap();
        assert!(a2.vr && a2.paths == 2);
        assert!(c.video_for(r"F:\StripChat\Alice\2026\October\NO VR\Mobile\03.mkv").unwrap().mobile);
        let bob = c.video_for(r"F:\StripChat\Bob\2025\May\NO VR\09.mkv").unwrap();
        assert!(bob.favorite && bob.paths == 2 && bob.model == "Bob");
        // the favourite's own path resolved to the same video and was dropped
        assert_eq!(c.videos().iter().filter(|v| v.model == "Bob").count(), 1);
        assert_eq!(c.video_for(r"C:\SM\unprocessed\Carol [SC]\25-11-2026.mkv").unwrap().model, "Carol");
        assert_eq!(c.video_for(r"D:\Movies\Heat (1995)\Heat.mkv").unwrap().model, "");
        assert!(c.video_for(r"C:\SM\downloads\Dave [SC]\28-11-2026.mkv").is_none());
    }

    #[test]
    fn curated_top_level_and_models() {
        let c = sample(Layout::Curated);
        let lib = Library::new(std::sync::Arc::new(crate::metrics::Hub::new()), 10);
        let root = c.children(&lib, ROOT_ID).unwrap();
        // no VR/Mobile symbols, empty pipeline folder not counted, movies only under Folders
        assert_eq!(titles(&root), ["[Live now:1]", "[Recent:3]", "[Models:3]", "[Favorites:1]", "[VR:1]", "[Mobile:1]", "[Normal:3]", "[Pipeline:2]", "[Folders:4]"]);
        assert_eq!(titles(&c.children(&lib, LIVE).unwrap()), [r"LIVE C:\SM\downloads\Dave [SC]\28-11-2026.mkv"]);
        // newest first
        assert_eq!(titles(&c.children(&lib, RECENT).unwrap()), [r"F:\StripChat\Alice\2026\November\NO VR\27.mkv", r"F:\StripChat\Alice\2026\November\VR\26.mkv", r"C:\SM\unprocessed\Carol [SC]\25-11-2026.mkv"]);
        let models = c.children(&lib, MODELS).unwrap();
        assert_eq!(titles(&models), ["[Alice:3]", "[Bob:1]", "[Carol:1]"]);
        let alice = id_of(&models, "Alice");
        let subs = c.children(&lib, &alice).unwrap();
        assert_eq!(titles(&subs), ["[All:3]", "[Normal:1]", "[Mobile:1]", "[VR:1]", "[2026-11:2]", "[2026-10:1]"]);
        assert_eq!(titles(&c.children(&lib, &id_of(&subs, "2026-10")).unwrap()), [r"F:\StripChat\Alice\2026\October\NO VR\Mobile\03.mkv"]);
        assert_eq!(c.children(&lib, &id_of(&subs, "All")).unwrap().len(), 3);
        assert_eq!(c.container(&lib, &alice), Some(("Alice".into(), MODELS.into())));
        assert_eq!(c.container(&lib, &id_of(&subs, "VR")), Some(("VR".into(), alice.clone())));
        // a model with one kind only gets no kind folders
        assert_eq!(titles(&c.children(&lib, &id_of(&models, "Bob")).unwrap()), ["[All:1]", "[2025-05:1]"]);
        assert_eq!(titles(&c.children(&lib, FAVORITES).unwrap()), [r"F:\StripChat\Bob\2025\May\NO VR\09.mkv"]);
        let vr = c.children(&lib, VR).unwrap();
        assert_eq!(titles(&vr), ["[Alice:1]"]);
        assert_eq!(titles(&c.children(&lib, &id_of(&vr, "Alice")).unwrap()), [r"F:\StripChat\Alice\2026\November\VR\26.mkv"]);
        assert_eq!(titles(&c.children(&lib, PIPELINE).unwrap()), ["[unprocessed:1]", "[downloads:1]"]);
        assert_eq!(titles(&c.children(&lib, FOLDERS).unwrap()), ["[StripChat:4]", "[unprocessed:1]", "[downloads:1]", "[Movies:1]"]);
        assert_eq!(c.container(&lib, RECENT), Some(("Recent".into(), "0".into())));
        assert!(c.children(&lib, "!nope").is_none() && c.children(&lib, "!m/zzzz").is_none() && c.container(&lib, "!m/zzzz").is_none());
    }

    #[test]
    fn folder_layout_is_live_plus_the_folders() {
        let c = sample(Layout::Folders);
        let lib = Library::new(std::sync::Arc::new(crate::metrics::Hub::new()), 10);
        assert_eq!(titles(&c.children(&lib, ROOT_ID).unwrap()), ["[Live recordings:1]", "[StripChat:4]", "[unprocessed:1]", "[To Check:0]", "[downloads:1]", "[Movies:1]"]);
        assert_eq!(c.container(&lib, LIVE), Some(("Live recordings".into(), "0".into())));
    }

    #[test]
    fn several_recordings_of_one_model_are_grouped() {
        let l = |p: &str, model: &str| LiveEntry { file: entry(p, p, 1, UNIX_EPOCH), model: model.into() };
        let live = vec![l(r"D:\dl\Zed [SC]\a.mkv", "Zed"), l(r"D:\dl\Amy [SC]\a.mkv", "Amy"), l(r"D:\dl\Amy [SC]\b.mkv", "amy"), l(r"D:\dl\x.mkv", "")];
        let mut o = opts(Layout::Folders);
        o.emoji = true;
        let c = Catalog::build(o, Vec::new(), Vec::new(), live, &|_| None, now());
        let lib = Library::new(std::sync::Arc::new(crate::metrics::Hub::new()), 10);
        assert_eq!(titles(&c.children(&lib, ROOT_ID).unwrap()), ["[● Live recordings:4]"]);
        let nodes = c.children(&lib, LIVE).unwrap();
        assert_eq!(titles(&nodes), [r"LIVE D:\dl\x.mkv", "[Amy:2]", r"LIVE D:\dl\Zed [SC]\a.mkv"]);
        let amy = id_of(&nodes, "Amy");
        assert_eq!(titles(&c.children(&lib, &amy).unwrap()), [r"LIVE D:\dl\Amy [SC]\a.mkv", r"LIVE D:\dl\Amy [SC]\b.mkv"]);
        assert_eq!(c.container(&lib, &amy), Some(("Amy".into(), LIVE.into())));
        assert_eq!(c.live_parent(r"d:\dl\amy [sc]\B.mkv"), Some(amy));
        assert_eq!(c.live_parent(r"D:\dl\Zed [SC]\a.mkv").as_deref(), Some(LIVE));
        assert_eq!(c.live_parent(r"D:\dl\other.mkv"), None);
        // nothing recording: the container is only kept when asked for
        let none = Catalog::build(opts(Layout::Folders), Vec::new(), Vec::new(), Vec::new(), &|_| None, now());
        assert!(none.children(&lib, ROOT_ID).unwrap().is_empty());
        let mut o = opts(Layout::Folders);
        o.always_live = true;
        let kept = Catalog::build(o, Vec::new(), Vec::new(), Vec::new(), &|_| None, now());
        assert_eq!(titles(&kept.children(&lib, ROOT_ID).unwrap()), ["[Live recordings:0]"]);
    }

    #[test]
    fn friendly_titles() {
        let c = sample(Layout::Curated);
        let info = MkvInfo { width: 1920, height: 1080, duration_sec: 42.0 * 60.0, ..Default::default() };
        let a2 = c.video_for(r"F:\StripChat\Alice\2026\November\VR\26.mkv").unwrap();
        let t = c.title(&a2.file, &info, false);
        assert!(t.starts_with("Alice · 2026-11-26 ") && t.ends_with(" · 42m · 1080p · VR"), "{t}");
        // through a view link: the same title
        let link = entry(r"F:\Stripchat VR\Alice\2026\November\26.mkv", r"F:\StripChat\Alice\2026\November\VR\26.mkv", 20, UNIX_EPOCH);
        assert_eq!(c.title(&link, &info, false), t);
        // no metadata yet: just what is known
        let bare = c.title(&a2.file, &MkvInfo::default(), false);
        assert!(bare.starts_with("Alice · 2026-11-26") && bare.ends_with(" · VR") && !bare.contains("p ·"), "{bare}");
        // movies keep their file name; live recordings are marked
        let movie = entry(r"D:\Movies\Heat (1995)\Heat.mkv", r"D:\Movies\Heat (1995)\Heat.mkv", 70, UNIX_EPOCH);
        assert_eq!(c.title(&movie, &info, false), "Heat");
        assert_eq!(c.title(&c.live()[0].file, &info, true), "● LIVE Dave · 28-11-2026");
        let mut o = opts(Layout::Curated);
        o.titles = TitleStyle::FileName;
        let raw = Catalog::build(o, vec![src(r"F:\StripChat", Role::Master, ViewKind::Other, r"F:\StripChat\Alice\2026\November\NO VR\27.mkv", r"F:\StripChat\Alice\2026\November\NO VR\27.mkv", 10)], Vec::new(), Vec::new(), &|_| None, now());
        assert_eq!(raw.title(&raw.videos()[0].file, &info, false), "27");
        assert_eq!(year_month(now()), "2026-11");
    }
}
