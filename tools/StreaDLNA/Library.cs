using System.Collections.Concurrent;
using System.Diagnostics;
using System.Net.Http;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace StreaDLNA;

// Filesystem-backed UPnP ContentDirectory. Browsing is lazy (we list a folder
// only when asked), so startup is instant and a huge library costs nothing until
// navigated. Metadata (duration/res/stereo/cover) is read on demand and cached.
public sealed class Library
{
    public static readonly string[] VideoExt = { ".mkv", ".mp4", ".webm", ".mov", ".m4v", ".avi", ".ts" };

    // Follow symlinks/junctions and never throw on an inaccessible entry.
    // AttributesToSkip=0 means reparse points (symlinks, junctions) are NOT skipped,
    // so a linked folder/file shows up and resolves to its target on browse.
    static readonly EnumerationOptions EnumOpts = new()
    {
        AttributesToSkip = 0,
        IgnoreInaccessible = true,
        RecurseSubdirectories = false,
    };

    // Copy-on-write snapshot: readers (Browse) grab the current array reference and
    // never block; the admin UI swaps in a new array under a lock, then persists.
    volatile string[] _roots;
    readonly object _rootsLock = new();
    readonly string _configPath;
    readonly ConcurrentDictionary<string, (DateTime mtime, MkvInfo info)> _metaCache = new(StringComparer.OrdinalIgnoreCase);
    readonly ConcurrentDictionary<string, (DateTime mtime, byte[] bytes)> _coverCache = new(StringComparer.OrdinalIgnoreCase);
    readonly ConcurrentDictionary<string, (DateTime mtime, bool has)> _hasVidCache = new(StringComparer.OrdinalIgnoreCase);
    readonly bool _posterLookup;

    // Thumbnail plumbing (shared across hosts).
    static readonly string ThumbsDir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "StreaDLNA", "thumbs");
    static readonly SemaphoreSlim FfmpegGate = new(2);          // cap concurrent ffmpeg frame grabs
    static readonly SemaphoreSlim PosterGate = new(3);          // cap concurrent online poster lookups
    static readonly HttpClient Http = new() { Timeout = TimeSpan.FromSeconds(8) };
    static readonly ConcurrentDictionary<string, byte> PosterMiss = new();  // negative cache (movie key -> not found this session)
    static readonly string[] SidecarNames = { "poster", "folder", "cover", "thumb", "movie", "fanart", "default" };
    static readonly string[] ImgExt = { ".jpg", ".jpeg", ".png", ".webp" };

    static Library() { try { Http.DefaultRequestHeaders.UserAgent.ParseAdd("StreaDLNA/1.0"); } catch { } }

    public Library(IEnumerable<string> roots, string configPath = null, bool posterLookup = false)
    {
        _configPath = configPath;
        _posterLookup = posterLookup;
        _roots = Normalize(roots);
    }

    static string[] Normalize(IEnumerable<string> roots) =>
        roots.Where(r => !string.IsNullOrWhiteSpace(r))
             .Select(r => r.Trim().Trim('"'))
             .Where(Directory.Exists)
             .Distinct(StringComparer.OrdinalIgnoreCase)
             .ToArray();

    // Persisted root list (one path per line). Returns null if none/unreadable.
    public static string[] LoadConfig(string configPath)
    {
        try
        {
            if (!File.Exists(configPath)) return null;
            var r = Normalize(File.ReadAllLines(configPath));
            return r.Length > 0 ? r : null;
        }
        catch { return null; }
    }

    void Save()
    {
        if (_configPath == null) return;
        try
        {
            var dir = Path.GetDirectoryName(_configPath);
            if (!string.IsNullOrEmpty(dir)) Directory.CreateDirectory(dir);
            File.WriteAllLines(_configPath, _roots);
        }
        catch { }
    }

    public void Persist() => Save();

    // Add a library root. Returns false if the path doesn't exist. Thread-safe;
    // persists on success.
    public bool AddRoot(string path)
    {
        if (string.IsNullOrWhiteSpace(path)) return false;
        path = path.Trim().Trim('"');
        if (!Directory.Exists(path)) return false;
        lock (_rootsLock)
        {
            if (_roots.Any(r => string.Equals(r, path, StringComparison.OrdinalIgnoreCase))) return true;
            _roots = _roots.Append(path).OrderBy(x => x, StringComparer.OrdinalIgnoreCase).ToArray();
            Save();
        }
        return true;
    }

    // Remove a library root by exact path. Returns false if it wasn't present.
    public bool RemoveRoot(string path)
    {
        if (string.IsNullOrWhiteSpace(path)) return false;
        path = path.Trim();
        lock (_rootsLock)
        {
            var next = _roots.Where(r => !string.Equals(r, path, StringComparison.OrdinalIgnoreCase)).ToArray();
            if (next.Length == _roots.Length) return false;
            _roots = next;
            Save();
        }
        return true;
    }

    // REVERSIBLE id = base64url(path). This is the whole reliability trick: a
    // media/thumbnail request resolves the path straight from the id, with NO
    // dependence on the client having browsed first (so a server restart, a
    // cached client view, or an out-of-order thumbnail request all still work).
    public string IdFor(string path)
    {
        if (path == "\0ROOT") return "0";
        return Convert.ToBase64String(Encoding.UTF8.GetBytes(path))
                      .Replace('+', '-').Replace('/', '_').TrimEnd('=');
    }

    // A content-version token (mtime+size). Appended to a video item's id/URLs so
    // that when StreaMonitor overwrites a recording at the SAME path, the id and
    // thumbnail/media URLs all change — SKYBOX then treats it as new content and
    // can NEVER show a stale cached thumbnail/title for it. Unchanged file == same
    // token == same id (so resume position etc. survive).
    // A recording still being written (touched in the last 2 minutes).
    public static bool IsLive(string path)
    {
        try { return (DateTime.UtcNow - File.GetLastWriteTimeUtc(RealPath(path))).TotalSeconds < 120; }
        catch { return false; }
    }

    public static string Version(string path)
    {
        try
        {
            var fi = new FileInfo(RealPath(path));
            // live files change every second: keep one stable id until the recording finishes
            if (IsLive(path)) return "live-" + fi.CreationTimeUtc.Ticks.ToString("x");
            return fi.LastWriteTimeUtc.Ticks.ToString("x") + "-" + fi.Length.ToString("x");
        }
        catch { return "0"; }
    }

    // mtime used for cache keys: bucketed to 10 min while live so thumbnails aren't regenerated per write
    static DateTime CacheTime(string path, DateTime mtime) =>
        (DateTime.UtcNow - mtime).TotalSeconds < 120 ? new DateTime(mtime.Ticks - mtime.Ticks % (TimeSpan.TicksPerMinute * 10), DateTimeKind.Utc) : mtime;

    // Versioned id for a file item: base64url(path) + "." + version.
    public string ItemId(string path) => IdFor(path) + "." + Version(path);

    public bool TryPath(string id, out string path)
    {
        path = null;
        if (string.IsNullOrEmpty(id)) return false;
        if (id == "0") { path = "\0ROOT"; return true; }
        try
        {
            // Strip any ".<version>" suffix (base64url itself never contains '.').
            int dot = id.IndexOf('.');
            var s = (dot >= 0 ? id.Substring(0, dot) : id).Replace('-', '+').Replace('_', '/');
            switch (s.Length % 4) { case 2: s += "=="; break; case 3: s += "="; break; }
            path = Encoding.UTF8.GetString(Convert.FromBase64String(s));
            return true;
        }
        catch { return false; }
    }
    public bool IsRoot(string id) => id == "0";
    public IReadOnlyList<string> Roots => _roots;

    // Resolve a symlink/junction to its final target. CRITICAL: FileInfo.Length and
    // Results.File report 0 bytes for a symlink itself (not its target), which makes
    // range streaming throw 500 ("can't play"). Our Stripchat VR tree is all file
    // symlinks into StripChat\...\VR\, so serving/sizing must use the real target.
    public static string RealPath(string path)
    {
        try { var t = File.ResolveLinkTarget(path, returnFinalTarget: true); return t?.FullName ?? path; }
        catch { return path; }
    }

    public MkvInfo Meta(string path)
    {
        try
        {
            var mtime = File.GetLastWriteTimeUtc(path);
            if (_metaCache.TryGetValue(path, out var c) && c.mtime == mtime) return c.info;
            MkvInfo info = null;
            if (path.EndsWith(".mkv", StringComparison.OrdinalIgnoreCase))
            {
                // Bounded: a slow/network file must never hang a Browse. On timeout
                // return empty WITHOUT caching so it can be read correctly later.
                using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(6));
                var reader = MkvMeta.FileRanges(path);
                try { info = MkvMeta.ReadAsync(reader, cts.Token).GetAwaiter().GetResult(); }
                catch (OperationCanceledException) { return new MkvInfo(); }
            }
            info ??= new MkvInfo();
            _metaCache[path] = (mtime, info);
            return info;
        }
        catch { return new MkvInfo(); }
    }

    // The embedded cover.jpg, or null. Cached in memory (covers are tiny).
    // Thumbnail for a video, resolved in order and cached:
    //   1. embedded cover.jpg (our processed recordings)
    //   2. a sidecar image in the folder (poster.jpg / folder.jpg / <name>.jpg ...)
    //   3. the real MOVIE POSTER by title+year (keyless iTunes lookup) — Movies host only
    //   4. an ffmpeg frame grab — so it is NEVER greyed out
    public byte[] Cover(string path)
    {
        DateTime mtime;
        try { mtime = CacheTime(path, File.GetLastWriteTimeUtc(path)); } catch { mtime = default; }
        if (_coverCache.TryGetValue(path, out var c) && c.mtime == mtime) return c.bytes;

        byte[] bytes = TryEmbeddedCover(path) ?? TrySidecarCover(path);
        if (bytes == null && _posterLookup) bytes = TryOnlinePoster(path);
        if (bytes == null) bytes = TryFrameGrab(path);

        // Cache non-null forever (by mtime). Cache null only briefly is impractical,
        // so we cache null too but a frame-grab almost always succeeds, so grey is rare.
        _coverCache[path] = (mtime, bytes);
        return bytes;
    }

    byte[] TryEmbeddedCover(string path)
    {
        try
        {
            var info = Meta(path);
            if (info.CoverOffset >= 0)
            {
                var reader = MkvMeta.FileRanges(path);
                using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(8));
                var b = MkvMeta.ReadCoverAsync(reader, info, cts.Token).GetAwaiter().GetResult();
                if (b != null && b.Length >= 3 && b[0] == 0xFF && b[1] == 0xD8) return b;
            }
        }
        catch { }
        return null;
    }

    static byte[] TrySidecarCover(string path)
    {
        try
        {
            var dir = Path.GetDirectoryName(path);
            if (string.IsNullOrEmpty(dir)) return null;
            var stem = Path.GetFileNameWithoutExtension(path);
            foreach (var e in ImgExt) { var f = Path.Combine(dir, stem + e); if (File.Exists(f)) return File.ReadAllBytes(f); }
            foreach (var n in SidecarNames) foreach (var e in ImgExt) { var f = Path.Combine(dir, n + e); if (File.Exists(f)) return File.ReadAllBytes(f); }
        }
        catch { }
        return null;
    }

    // Parse "Title (Year)" out of a filename, stripping release tags.
    static (string title, int? year) ParseMovie(string path)
    {
        var name = Path.GetFileNameWithoutExtension(path);
        if (string.IsNullOrWhiteSpace(name)) return (null, null);
        int? year = null;
        string title = name;
        // Prefer a bracketed "(2009)" so titles like "2012 (2009)" keep their name.
        var ym = Regex.Match(name, @"\((19|20)\d{2}\)");
        if (ym.Success) { year = int.Parse(ym.Value.Trim('(', ')')); title = name.Substring(0, ym.Index); }
        else
        {
            ym = Regex.Match(name, @"(?<!\d)(19|20)\d{2}(?!\d)");
            if (ym.Success && ym.Index > 0) { year = int.Parse(ym.Value); title = name.Substring(0, ym.Index); }
        }
        title = Regex.Replace(title, @"[\(\[\{].*?[\)\]\}]", " ");
        title = Regex.Replace(title, @"(?i)\b(1080p|2160p|720p|480p|4k|uhd|bluray|blu-ray|bdrip|brrip|webrip|web-dl|hdrip|dvdrip|x264|x265|hevc|h ?264|h ?265|aac|ac3|dts|ddp?5 ?1|remux|proper|repack|extended|unrated|imax|sbs|hsbs|ou|tab|3d|half.?sbs)\b.*$", " ");
        // Cut at a TV season/episode marker so a series episode isn't matched to a random movie.
        var se = Regex.Match(title, @"(?i)[\s._\-]+(S\d{1,2}\s?E\d{1,2}|\d{1,2}x\d{2}|E\d{2}|Episode|Season|Stagione)\b");
        if (se.Success) title = title.Substring(0, se.Index);
        title = title.Replace('.', ' ').Replace('_', ' ');
        title = Regex.Replace(title, @"\s+", " ").Trim(' ', '-', '–');
        return title.Length == 0 ? (null, year) : (title, year);
    }

    // TV layout: <Show>/Season N/<episode>  ->  ("Show", N)
    static (string show, int season) ParseTv(string path)
    {
        var parts = path.Split('\\', '/');
        for (int i = parts.Length - 2; i >= 1; i--)
        {
            var m = Regex.Match(parts[i], @"(?i)^(season|stagione)\s*(\d+)");
            if (!m.Success) continue;
            var show = Regex.Replace(parts[i - 1], @"\s*[\(\[].*?[\)\]]", "").Trim();
            return (show.Length > 0 ? show : null, int.Parse(m.Groups[2].Value));
        }
        // No Season folder (e.g. 3D Series\Rick and Morty 3D\Rick and Morty - S01E01_3DFF_FSBS.mkv):
        // take the show from the filename before SxxEyy, else the folder (minus " 3D").
        var fn = Path.GetFileNameWithoutExtension(path);
        var se = Regex.Match(fn, @"(?i)^(.*?)[\s._\-]*S(\d{1,2})\s?E\d{1,3}");
        if (se.Success)
        {
            var show = Regex.Replace(se.Groups[1].Value, @"[\s._\-]+$", "").Trim();
            if (show.Length == 0 && parts.Length >= 2) show = Regex.Replace(parts[^2], @"(?i)\s*3D$", "").Trim();
            show = Regex.Replace(show, @"\s*[\(\[].*?[\)\]]", "").Trim();
            if (show.Length > 0) return (show, int.Parse(se.Groups[2].Value));
        }
        return (null, 0);
    }

    // A poster result must actually be the title we looked up (else fall back to a frame).
    static bool TitleMatches(string query, string cand)
    {
        static string N(string s) => Regex.Replace((s ?? "").ToLowerInvariant(), @"[^a-z0-9]+", " ").Trim();
        var words = N(query).Split(' ', StringSplitOptions.RemoveEmptyEntries).Where(w => w.Length >= 3 && w != "the" && w != "and").ToArray();
        if (words.Length == 0) return true;   // very short titles ("X2"): trust the year/first-hit logic
        var c = N(cand);
        int hits = words.Count(w => c.Contains(w));
        return words.Length <= 2 ? hits == words.Length : hits >= words.Length - 1;
    }

    byte[] TryOnlinePoster(string path)
    {
        var (show, season) = ParseTv(path);
        string title; int? year = null;
        if (show != null) title = show; else (title, year) = ParseMovie(path);
        if (title == null) return null;
        string key = (show != null ? $"tv|{title}|{season}" : title + "|" + (year?.ToString() ?? "")).ToLowerInvariant();
        if (PosterMiss.ContainsKey(key)) return null;
        string cacheFile = Path.Combine(ThumbsDir, "poster-" + Hash(key) + ".jpg");
        try { if (File.Exists(cacheFile)) return File.ReadAllBytes(cacheFile); } catch { }
        if (!PosterGate.Wait(TimeSpan.FromSeconds(12))) return null;
        try
        {
            // NOTE: iTunes' media=movie filter returns 0 results (seems broken); a
            // plain term search works, so we filter to kind=="feature-movie" ourselves.
            string api = "https://itunes.apple.com/search?country=US&limit=25" + (show != null ? "&entity=tvSeason" : "") + "&term=" + Uri.EscapeDataString(title);
            string json = Http.GetStringAsync(api).GetAwaiter().GetResult();
            using var doc = JsonDocument.Parse(json);
            if (!doc.RootElement.TryGetProperty("results", out var results) || results.GetArrayLength() == 0) { PosterMiss[key] = 1; return null; }
            JsonElement best = default; bool have = false;
            foreach (var r in results.EnumerateArray())
            {
                if (!r.TryGetProperty("artworkUrl100", out _)) continue;
                if (show != null)
                {
                    // TV: "Rick and Morty, Season 1" — must name the show; prefer the right season
                    var cn = r.TryGetProperty("collectionName", out var cv) ? cv.GetString() ?? "" : "";
                    if (!TitleMatches(show, cn)) continue;
                    if (season > 0 && Regex.IsMatch(cn, $@"(?i)season\s*{season}\b")) { best = r; have = true; break; }
                    if (!have) { best = r; have = true; }
                    continue;
                }
                if (!r.TryGetProperty("kind", out var kind) || kind.GetString() != "feature-movie") continue;
                var tn = r.TryGetProperty("trackName", out var tv) ? tv.GetString() ?? "" : "";
                if (!TitleMatches(title, tn)) continue;   // never use a wrong movie's poster
                bool yearOk = year.HasValue && r.TryGetProperty("releaseDate", out var rd) && rd.ValueKind == JsonValueKind.String && (rd.GetString() ?? "").StartsWith(year.Value.ToString());
                if (yearOk) { best = r; have = true; break; }
                if (!have) { best = r; have = true; }   // first feature-movie as fallback
            }
            if (!have) { PosterMiss[key] = 1; return null; }
            string art = best.GetProperty("artworkUrl100").GetString();
            if (string.IsNullOrEmpty(art)) { PosterMiss[key] = 1; return null; }
            string hi = Regex.Replace(art, @"/\d+x\d+bb\.(jpg|png)", "/600x600bb.$1");  // request a bigger poster
            byte[] bytes = Http.GetByteArrayAsync(hi).GetAwaiter().GetResult();
            if (bytes == null || bytes.Length < 200) { PosterMiss[key] = 1; return null; }
            try { Directory.CreateDirectory(ThumbsDir); File.WriteAllBytes(cacheFile, bytes); } catch { }
            return bytes;
        }
        catch { return null; }
        finally { PosterGate.Release(); }
    }

    byte[] TryFrameGrab(string path)
    {
        double dur = 0;
        try { dur = Meta(path).DurationSec; } catch { }
        int seek = dur > 30 ? (int)(dur * 0.15) : (dur > 2 ? (int)(dur / 2) : 60);
        return FfmpegJpeg(path, seek);
    }

    // Grab a single frame as JPEG via ffmpeg, cached on disk by path+mtime.
    static byte[] FfmpegJpeg(string input, int seekSeconds)
    {
        string cacheFile = null;
        try
        {
            long mt = CacheTime(input, File.GetLastWriteTimeUtc(input)).Ticks;
            cacheFile = Path.Combine(ThumbsDir, "frame-" + Hash(input) + "-" + mt.ToString("x") + ".jpg");
            if (File.Exists(cacheFile)) return File.ReadAllBytes(cacheFile);
        }
        catch { }
        if (!FfmpegGate.Wait(TimeSpan.FromSeconds(30))) return null;
        try
        {
            var psi = new ProcessStartInfo("ffmpeg") { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false, CreateNoWindow = true };
            foreach (var a in new[] { "-nostdin", "-hide_banner", "-loglevel", "error" }) psi.ArgumentList.Add(a);
            if (seekSeconds > 0) { psi.ArgumentList.Add("-ss"); psi.ArgumentList.Add(seekSeconds.ToString()); }
            foreach (var a in new[] { "-i", input, "-frames:v", "1", "-vf", "scale=600:-2", "-q:v", "4", "-f", "mjpeg", "pipe:1" }) psi.ArgumentList.Add(a);
            using var p = Process.Start(psi);
            using var ms = new MemoryStream();
            var copy = p.StandardOutput.BaseStream.CopyToAsync(ms);
            p.StandardError.ReadToEnd();
            if (!p.WaitForExit(25000)) { try { p.Kill(true); } catch { } return null; }
            copy.GetAwaiter().GetResult();
            var bytes = ms.ToArray();
            if (bytes.Length < 3 || bytes[0] != 0xFF || bytes[1] != 0xD8) return null;
            if (cacheFile != null) try { Directory.CreateDirectory(ThumbsDir); File.WriteAllBytes(cacheFile, bytes); } catch { }
            return bytes;
        }
        catch { return null; }
        finally { FfmpegGate.Release(); }
    }

    static string Hash(string s) => Convert.ToHexString(SHA1.HashData(Encoding.UTF8.GetBytes(s))).Substring(0, 16);

    // Human-readable VR tag from Matroska stereo/projection, or "" for flat 2D.
    public static string VrLabel(MkvInfo m)
    {
        if (m == null) return "";
        string layout = m.StereoMode switch { 1 or 11 => "SBS", 2 or 3 => "TB", _ => "" };
        if (layout == "" && m.ProjectionType < 0) return "";
        if (m.ProjectionType == 1) // equirectangular
        {
            bool is180;
            if (m.HasProjectionBounds) is180 = (ulong)m.BoundLeft + m.BoundRight >= 0x60000000UL;
            else { double w = m.Width, h = m.Height; if (layout == "SBS") w /= 2; else if (layout == "TB") h /= 2; is180 = h > 0 && w / h < 1.5; }
            return (is180 ? "180° Fisheye" : "360°") + (layout == "" ? "" : " " + layout);
        }
        return layout; // flat SBS/TB (3D screen)
    }

    // SKYBOX filename keyword for a VR file. SKYBOX matches these (case-insensitive)
    // in the file/folder name and PRIORITIZES them over its own detection, so this
    // overrides the equirectangular tag that these fisheye recordings carry and makes
    // SKYBOX project them as 180 fisheye (otherwise they play warped). Appended to the
    // advertised stream filename only (does not affect how the media id resolves).
    public static string SkyboxVrTag(MkvInfo m)
    {
        if (m == null || m.ProjectionType != 1) return ""; // only spherical/VR content
        string lt = m.StereoMode switch { 1 or 11 => "LR", 2 or 3 => "TB", _ => "2D" };
        bool is180;
        if (m.HasProjectionBounds) is180 = (ulong)m.BoundLeft + m.BoundRight >= 0x60000000UL;
        else { double w = m.Width, h = m.Height; if (lt == "LR") w /= 2; else if (lt == "TB") h /= 2; is180 = h > 0 && w / h < 1.5; }
        return is180 ? $"{lt}_180_FISHEYE" : $"{lt}_360";
    }

    public static bool IsVideo(string path)
    {
        var e = Path.GetExtension(path);
        foreach (var x in VideoExt) if (string.Equals(e, x, StringComparison.OrdinalIgnoreCase)) return true;
        return false;
    }

    // Children of a container id: top-level roots for "0", else the folder.
    // Returns (folders, files) with folders first, both alphabetically.
    public (List<string> folders, List<string> files) Children(string id)
    {
        var folders = new List<string>();
        var files = new List<string>();
        var candidateDirs = new List<string>();
        try
        {
            if (IsRoot(id))
            {
                candidateDirs.AddRange(_roots);
            }
            else
            {
                if (!TryPath(id, out var path) || !Directory.Exists(path)) return (folders, files);
                foreach (var d in Directory.EnumerateDirectories(path, "*", EnumOpts))
                    candidateDirs.Add(d);
                foreach (var f in Directory.EnumerateFiles(path, "*", EnumOpts))
                    if (IsVideo(f)) files.Add(f);
            }
            // Hide folders that contain no video anywhere beneath them (recursive,
            // cached, bounded). Checked in parallel; fail-safe shows on uncertainty.
            var keep = new ConcurrentBag<string>();
            if (candidateDirs.Count > 0)
                Parallel.ForEach(candidateDirs, new ParallelOptions { MaxDegreeOfParallelism = 8 },
                    d => { if (HasVideos(d)) keep.Add(d); });
            folders.AddRange(keep);
            folders.Sort(StringComparer.OrdinalIgnoreCase);
            files.Sort(StringComparer.OrdinalIgnoreCase);
        }
        catch { }
        return (folders, files);
    }

    // True if the folder (recursively) contains at least one video. Cached by the
    // folder's mtime; bounded by a dir count + time budget; fail-safe returns true
    // (we never hide a folder we couldn't fully verify as empty).
    // Time-based (not mtime-based): a new recording deep inside doesn't touch the top
    // folder's mtime, so an mtime cache would keep "empty" forever. Re-check empties
    // every 30s; trust a positive for 10 min.
    public bool HasVideos(string path)
    {
        var now = DateTime.UtcNow;
        if (_hasVidCache.TryGetValue(path, out var c) && (now - c.mtime).TotalSeconds < (c.has ? 600 : 30)) return c.has;
        bool has;
        try { has = ScanHasVideo(path); } catch { has = true; }
        _hasVidCache[path] = (now, has);
        return has;
    }

    static bool ScanHasVideo(string root)
    {
        var sw = Stopwatch.StartNew();
        var stack = new Stack<string>();
        stack.Push(root);
        int dirs = 0;
        while (stack.Count > 0)
        {
            if (dirs > 4000 || sw.Elapsed.TotalSeconds > 3) return true; // fail-safe
            var dir = stack.Pop();
            dirs++;
            try
            {
                foreach (var f in Directory.EnumerateFiles(dir, "*", EnumOpts))
                    if (IsVideo(f)) return true;
                foreach (var d in Directory.EnumerateDirectories(dir, "*", EnumOpts))
                    stack.Push(d);
            }
            catch { }
        }
        return false;
    }

    public string ParentId(string id)
    {
        if (IsRoot(id)) return "-1";
        if (!TryPath(id, out var path)) return "0";
        // a configured root's parent is the UPnP root
        foreach (var r in _roots) if (string.Equals(r, path, StringComparison.OrdinalIgnoreCase)) return "0";
        var parent = Path.GetDirectoryName(path);
        return string.IsNullOrEmpty(parent) ? "0" : IdFor(parent);
    }
}
