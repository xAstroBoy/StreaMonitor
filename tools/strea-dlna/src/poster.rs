//! Posters for movies and series that carry no picture of their own.
//!
//! The title (and year) come from the folder layout: in a folder named like
//! "Series" or "Anime" a video belongs to the show named by the first folder
//! below the shared one ("Supernatural", "Lucifer (2016)"); elsewhere it is a
//! movie named by its file ("Zombieland Double Tap (2019).mkv") or, failing a
//! year there, by its folder. The poster is looked up with IMDb's public title
//! suggestions (only the title is sent) and cached on disk, a miss included,
//! so each title is asked for once.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use dashmap::DashMap;
use parking_lot::Mutex;
use sha1::{Digest, Sha1};

/// A title not found is asked for again after this long.
const RETRY_MISS: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Movie,
    Show,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub kind: Kind,
    pub title: String,
    pub year: Option<u32>,
}

/// Words after which a scene-style file name carries no more title.
const TAGS: [&str; 22] = [
    "1080p", "720p", "2160p", "480p", "4k", "uhd", "bluray", "blu-ray", "brrip", "bdrip", "webrip", "web-dl", "web", "hdrip", "dvdrip", "x264", "x265", "h264", "hevc", "hdtv", "remux", "3d",
];

fn year_of(s: &str) -> Option<u32> {
    s.parse::<u32>().ok().filter(|y| s.len() == 4 && (1900..=2100).contains(y))
}

/// "Zombieland Double Tap (2019)" / "The.Last.Mimzy.2007.1080p.WEBRip" /
/// "DRAGON BALL SUPER (2015-2018)" → title and year.
pub fn clean_title(raw: &str) -> (String, Option<u32>) {
    let spaced: String = raw.chars().map(|c| if c == '.' || c == '_' { ' ' } else { c }).collect();
    let mut title: Vec<&str> = Vec::new();
    let mut year = None;
    for word in spaced.split_whitespace() {
        let bare = word.trim_matches(|c: char| "()[]{}".contains(c));
        // "(2015-2018)" and "2019" end the title
        if let Some(y) = year_of(bare).or_else(|| bare.split('-').next().and_then(year_of).filter(|_| bare.len() == 9)) {
            if !title.is_empty() {
                year = Some(y);
                break;
            }
        }
        if word.starts_with('[') || TAGS.contains(&bare.to_lowercase().as_str()) {
            break;
        }
        // "Toriko 001-147": an episode range ends it
        let range = bare.split_once('-').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && a.chars().chain(b.chars()).all(|c| c.is_ascii_digit()));
        if range && !title.is_empty() {
            break;
        }
        // "Shameless (US)": a tag in brackets is not part of the title
        if word.starts_with('(') && word.ends_with(')') && !title.is_empty() {
            continue;
        }
        title.push(word);
    }
    let t = title.join(" ").trim_matches(|c: char| c == '-' || c == ' ' || c == '(').trim().to_owned();
    (t, year)
}

fn is_show_root(name: &str) -> bool {
    let n = name.to_lowercase();
    ["series", "serie", "anime", "shows", "tv"].iter().any(|w| n.split([' ', '-', '_']).any(|t| t == *w))
}

/// What to look up for `path`, a video inside the shared folder `root`.
pub fn query_for(root: &Path, path: &Path) -> Option<Query> {
    let rel = path.strip_prefix(root).ok()?;
    let comps: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let root_name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if is_show_root(&root_name) && comps.len() >= 2 {
        let (title, year) = clean_title(&comps[0]);
        return (!title.is_empty()).then_some(Query { kind: Kind::Show, title, year });
    }
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    let (mut title, mut year) = clean_title(&stem);
    if year.is_none() && comps.len() >= 2 {
        // "Avatar\Avatar (2009).mkv" has it; "Movie (2001)\movie.mkv" in the folder
        let (t, y) = clean_title(&comps[comps.len() - 2]);
        if y.is_some() {
            (title, year) = (t, y);
        }
    }
    (!title.is_empty() && title.chars().any(char::is_alphabetic)).then_some(Query { kind: Kind::Movie, title, year })
}

#[derive(serde::Deserialize)]
struct Suggestions {
    #[serde(default)]
    d: Vec<Suggestion>,
}

#[derive(serde::Deserialize)]
struct Suggestion {
    #[serde(default)]
    id: String,
    #[serde(default)]
    i: Option<SuggestionImage>,
    #[serde(default)]
    qid: String,
    #[serde(default)]
    y: Option<u32>,
    /// The title it found.
    #[serde(default)]
    l: String,
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// Whether a found title is the one asked for: most words of the title are
/// in it ("Phoenx Wright" must not become "Flight of the Phoenix").
fn same_title(asked: &str, found: &str) -> bool {
    let found = words(found);
    let asked = words(asked);
    let hits = asked.iter().filter(|w| found.contains(w)).count();
    !asked.is_empty() && hits * 3 >= asked.len() * 2
}

#[derive(serde::Deserialize)]
struct SuggestionImage {
    #[serde(rename = "imageUrl", default)]
    image_url: String,
}

/// The best suggestion's picture: right kind first, then the year.
fn pick(q: &Query, body: &str) -> Option<String> {
    let s: Suggestions = serde_json::from_str(body).ok()?;
    let kind_ok = |qid: &str| match q.kind {
        Kind::Show => qid.starts_with("tv") && qid != "tvMovie",
        Kind::Movie => matches!(qid, "movie" | "tvMovie" | "video" | "short"),
    };
    s.d.iter()
        .filter(|x| x.id.starts_with("tt") && x.i.as_ref().is_some_and(|i| !i.image_url.is_empty()) && same_title(&q.title, &x.l))
        .enumerate()
        .max_by_key(|(rank, x)| {
            let year = match (q.year, x.y) {
                (Some(a), Some(b)) if a == b => 2,
                (Some(a), Some(b)) if a.abs_diff(b) <= 1 => 1,
                (None, _) => 1,
                _ => 0,
            };
            (kind_ok(&x.qid) as u8, year, usize::MAX - rank)
        })
        .and_then(|(_, x)| x.i.as_ref().map(|i| i.image_url.clone()))
}

/// Amazon image URLs take a size: 500 px wide is plenty for a player.
fn sized(url: &str) -> String {
    match url.rfind("._V1_") {
        Some(i) => format!("{}._V1_SX500.jpg", &url[..i]),
        None => url.to_owned(),
    }
}

fn hash(s: &str) -> String {
    Sha1::digest(s.as_bytes()).iter().take(10).map(|b| format!("{b:02x}")).collect()
}

pub struct Posters {
    dir: PathBuf,
    agent: ureq::Agent,
    /// One lookup per title at a time (all episodes of a show ask at once).
    locks: DashMap<String, Arc<Mutex<()>>>,
}

impl Posters {
    pub fn new(dir: PathBuf) -> Posters {
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(8)).user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)").build();
        Posters { dir, agent, locks: DashMap::new() }
    }

    /// The poster of `q` (JPEG), from the disk cache or looked up once.
    pub fn get(&self, q: &Query) -> Option<Vec<u8>> {
        let key = hash(&format!("{:?}|{}|{:?}", q.kind, q.title.to_lowercase(), q.year));
        let lock = self.locks.entry(key.clone()).or_default().clone();
        let _held = lock.lock();
        let hit = self.dir.join(format!("{key}.jpg"));
        let miss = self.dir.join(format!("{key}.none"));
        if let Ok(b) = std::fs::read(&hit) {
            return Some(b);
        }
        let fresh_miss = std::fs::metadata(&miss).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age < RETRY_MISS);
        if fresh_miss {
            return None;
        }
        let _ = std::fs::create_dir_all(&self.dir);
        match self.lookup(q) {
            Some(b) => {
                let _ = std::fs::write(&hit, &b);
                let _ = std::fs::remove_file(&miss);
                Some(b)
            }
            None => {
                let _ = std::fs::write(&miss, q.title.as_bytes());
                None
            }
        }
    }

    fn lookup(&self, q: &Query) -> Option<Vec<u8>> {
        let term: String = q.title.to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == ' ').collect();
        let term = term.split_whitespace().collect::<Vec<_>>().join(" ");
        let first = term.chars().next()?;
        let url = format!("https://v2.sg.media-imdb.com/suggestion/{first}/{}.json", encode(&term));
        let body = self.agent.get(&url).call().ok()?.into_string().ok()?;
        let image = pick(q, &body)?;
        let mut bytes = Vec::new();
        let resp = self.agent.get(&sized(&image)).call().or_else(|_| self.agent.get(&image).call()).ok()?;
        std::io::Read::read_to_end(&mut resp.into_reader().take(8 << 20), &mut bytes).ok()?;
        bytes.starts_with(&[0xFF, 0xD8]).then_some(bytes)
    }
}

use std::io::Read as _;

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_from_names() {
        assert_eq!(clean_title("Zombieland Double Tap (2019)"), ("Zombieland Double Tap".into(), Some(2019)));
        assert_eq!(clean_title("The.Last.Mimzy.2007.1080p.WEBRip.x264.AAC-[YTS.MX]"), ("The Last Mimzy".into(), Some(2007)));
        assert_eq!(clean_title("DRAGON BALL SUPER (2015-2018)"), ("DRAGON BALL SUPER".into(), Some(2015)));
        assert_eq!(clean_title("Supernatural"), ("Supernatural".into(), None));
        assert_eq!(clean_title("2012 (2009)"), ("2012".into(), Some(2009)));
        assert_eq!(clean_title("The Dark Knight (2008) "), ("The Dark Knight".into(), Some(2008)));
        assert_eq!(clean_title("Coyote.Vs.Acme.2026.1080P-Dual-Lat"), ("Coyote Vs Acme".into(), Some(2026)));
        assert_eq!(clean_title("Toriko 001-147"), ("Toriko".into(), None));
        assert_eq!(clean_title("Shameless (US) (2011)"), ("Shameless".into(), Some(2011)));
        assert_eq!(clean_title("Rick and Morty 3D"), ("Rick and Morty".into(), None));
        assert_eq!(clean_title("Star Trek (2009) No3D"), ("Star Trek".into(), Some(2009)));
        assert_eq!(clean_title("Boo.2!.A.Madea.Halloween.2017.1080p.BluRay.x264-[YTS.AG]"), ("Boo 2! A Madea Halloween".into(), Some(2017)));
    }

    #[test]
    fn queries_follow_the_layout() {
        let r = Path::new(r"D:\Movies\Series");
        let q = query_for(r, Path::new(r"D:\Movies\Series\Supernatural\Season 9\6) Heaven Can't Wait.mkv")).unwrap();
        assert_eq!(q, Query { kind: Kind::Show, title: "Supernatural".into(), year: None });
        let q = query_for(Path::new(r"D:\Movies\3D Series"), Path::new(r"D:\Movies\3D Series\Lucifer (2016)\x.mkv")).unwrap();
        assert_eq!((q.kind, q.title.as_str(), q.year), (Kind::Show, "Lucifer", Some(2016)));
        let q = query_for(Path::new(r"D:\Movies\Cinema"), Path::new(r"D:\Movies\Cinema\Zombieland\Zombieland Double Tap (2019).mkv")).unwrap();
        assert_eq!(q, Query { kind: Kind::Movie, title: "Zombieland Double Tap".into(), year: Some(2019) });
        let q = query_for(Path::new(r"D:\Movies\Cinema"), Path::new(r"D:\Movies\Cinema\Heat (1995)\heat.mkv")).unwrap();
        assert_eq!((q.title.as_str(), q.year), ("Heat", Some(1995)));
        // a show root needs a show folder
        assert_eq!(query_for(r, Path::new(r"D:\Movies\Series\loose.mkv")).map(|q| q.kind), Some(Kind::Movie));
        assert!(query_for(Path::new(r"D:\Movies\Cinema"), Path::new(r"D:\Movies\Cinema\07.mkv")).is_none());
    }

    #[test]
    fn best_suggestion() {
        let body = r#"{"d":[
            {"id":"tt0460681","l":"Supernatural","i":{"imageUrl":"https://m.media-amazon.com/images/M/show._V1_.jpg"},"qid":"tvSeries","y":2005},
            {"id":"tt0000001","l":"Supernatural","i":{"imageUrl":"https://m.media-amazon.com/images/M/movie._V1_.jpg"},"qid":"movie","y":2005},
            {"id":"tt0000002","l":"Flight of the Phoenix","i":{"imageUrl":"https://x/phoenix.jpg"},"qid":"movie","y":2004},
            {"id":"nm0000001","l":"Supernatural","i":{"imageUrl":"https://x/person.jpg"},"qid":"","y":null}]}"#;
        let typo = Query { kind: Kind::Show, title: "Phoenx Wright Ace Attorney".into(), year: None };
        assert!(pick(&typo, body).is_none());
        assert!(same_title("Fantastic Beasts - The Crimes of Grindelwald", "Fantastic Beasts: The Crimes of Grindelwald"));
        let show = Query { kind: Kind::Show, title: "Supernatural".into(), year: None };
        assert_eq!(pick(&show, body).as_deref(), Some("https://m.media-amazon.com/images/M/show._V1_.jpg"));
        let movie = Query { kind: Kind::Movie, title: "Supernatural".into(), year: Some(2005) };
        assert_eq!(pick(&movie, body).as_deref(), Some("https://m.media-amazon.com/images/M/movie._V1_.jpg"));
        assert_eq!(sized("https://m.media-amazon.com/images/M/abc._V1_.jpg"), "https://m.media-amazon.com/images/M/abc._V1_SX500.jpg");
        assert!(pick(&show, "garbage").is_none());
        assert_eq!(encode("can't stop"), "can%27t%20stop");
    }
}
