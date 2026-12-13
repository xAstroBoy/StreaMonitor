// StreaDLNA — a small, RELIABLE DLNA/UPnP MediaServer for the StreaMonitor
// library, built to replace SKYBOX's flaky AirScreen backend for simply
// watching recordings on the headset.
//
// Why DLNA (not AirScreen): DLNA is a STANDARD protocol, so it is independent of
// SKYBOX versions (the PC SKYBOX 1.1.9 vs Quest 2.0.2 mismatch is exactly what
// breaks AirScreen). SKYBOX's built-in DLNA client talks to any compliant server.
//
// What it does: SSDP discovery, a MediaServer device description, a
// ContentDirectory Browse that walks the library folders, embedded cover.jpg as
// the thumbnail (upnp:albumArtURI), the Matroska StereoMode/Projection shown as a
// VR tag in the title, duration/resolution/size in <res>, and full HTTP Range
// streaming. No accounts, no tokens, no desktop-stream feature.
//
// usage: StreaDLNA.exe [--port 8200] [--name StreaMonitor] [--root "F:\StripChat"] [-v]

using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using Microsoft.AspNetCore.Http.Extensions;
using StreaDLNA;

var opts = Options.Parse(args);

// Roots are persisted so edits made in the web UI survive restarts.
// Precedence: explicit CLI --root  >  saved config  >  built-in defaults.
// Per-host config file (keyed by name) so "StreaMonitor" and "Movies" each keep
// their own folder list independently.
var safeName = string.Join("_", opts.Name.Split(Path.GetInvalidFileNameChars()));
var configPath = Path.Combine(
    Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
    "StreaDLNA", $"roots.{safeName}.txt");
IEnumerable<string> initialRoots;
if (opts.RootsFromCli)
    initialRoots = opts.Roots;
else
    initialRoots = Library.LoadConfig(configPath) ?? (IEnumerable<string>)opts.Roots;

var library = new Library(initialRoots, configPath, opts.Posters);
library.Persist(); // make sure a config file exists so the UI has somewhere to write

// Where "favorite" drops its symlinks (a configured root so SKYBOX browses it).
string FavoritesDir = @"F:\Favorites";

if (library.Roots.Count == 0)
    Console.Error.WriteLine("StreaDLNA: no library roots yet — add one in the web UI at the address below.");

var localIp = GetLocalIPv4();
// Stable per machine+name (NOT per root set) so restarts/edits keep the same
// device identity and SKYBOX doesn't accumulate duplicate "StreaMonitor" servers.
var uuid = "uuid:" + new Guid(MD5.HashData(Encoding.UTF8.GetBytes("StreaDLNA|" + Environment.MachineName + "|" + opts.Name))).ToString();

Console.WriteLine($"StreaDLNA '{opts.Name}'  http://{localIp}:{opts.Port}/  (UDN {uuid})");
foreach (var r in library.Roots) Console.WriteLine($"  root: {r}");
Console.WriteLine($"  manage folders in a browser: http://{localIp}:{opts.Port}/");

using var ssdp = new Ssdp(localIp, opts.Port, uuid, opts.Verbose);
ssdp.Start();

var builder = WebApplication.CreateBuilder();
builder.Logging.ClearProviders();
builder.WebHost.ConfigureKestrel(k => k.Listen(IPAddress.Any, opts.Port));
var app = builder.Build();

// Lightweight request log (method, path, Range, status). Always on for /media and
// SOAP so playback problems are diagnosable; full detail when -v.
app.Use(async (ctx, next) =>
{
    await next();
    var p = ctx.Request.Path.Value ?? "";
    bool interesting = opts.Verbose || p.StartsWith("/media") || p.StartsWith("/cd/") || p.StartsWith("/thumb");
    if (interesting)
    {
        string range = ctx.Request.Headers.Range.ToString();
        Console.WriteLine($"{DateTime.Now:HH:mm:ss} {ctx.Request.Method} {p}{(string.IsNullOrEmpty(range) ? "" : " [" + range + "]")} -> {ctx.Response.StatusCode}");
    }
});

string BaseUrl(HttpRequest r) => $"http://{localIp}:{opts.Port}";

// ── Device description ────────────────────────────────────────────────────────
app.MapGet("/description.xml", (HttpContext ctx) =>
{
    string xml =
$@"<?xml version=""1.0""?>
<root xmlns=""urn:schemas-upnp-org:device-1-0"" xmlns:dlna=""urn:schemas-dlna-org:device-1-0"">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>
    <friendlyName>{Esc(opts.Name)}</friendlyName>
    <manufacturer>StreaMonitor</manufacturer>
    <manufacturerURL>https://github.com/</manufacturerURL>
    <modelDescription>StreaMonitor library</modelDescription>
    <modelName>StreaDLNA</modelName>
    <modelNumber>1.0</modelNumber>
    <serialNumber>1</serialNumber>
    <UDN>{uuid}</UDN>
    <dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId>
        <SCPDURL>/cd_scpd.xml</SCPDURL>
        <controlURL>/cd/control</controlURL>
        <eventSubURL>/cd/event</eventSubURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId>
        <SCPDURL>/cm_scpd.xml</SCPDURL>
        <controlURL>/cm/control</controlURL>
        <eventSubURL>/cm/event</eventSubURL>
      </service>
    </serviceList>
  </device>
</root>";
    return Results.Content(xml, "text/xml; charset=\"utf-8\"");
});

app.MapGet("/cd_scpd.xml", () => Results.Content(ContentDirectoryScpd, "text/xml; charset=\"utf-8\""));
app.MapGet("/cm_scpd.xml", () => Results.Content(ConnectionManagerScpd, "text/xml; charset=\"utf-8\""));

// ── ContentDirectory control (Browse) ────────────────────────────────────────
app.MapPost("/cd/control", async (HttpContext ctx) =>
{
    string body;
    using (var sr = new StreamReader(ctx.Request.Body)) body = await sr.ReadToEndAsync();

    string action = SoapArg(ctx.Request.Headers["SOAPACTION"].ToString(), body);
    if (!action.Contains("Browse"))
        return SoapFault(ctx, 401, "Invalid Action");

    string objectId = XmlArg(body, "ObjectID") ?? "0";
    string flag = XmlArg(body, "BrowseFlag") ?? "BrowseDirectChildren";
    int start = int.TryParse(XmlArg(body, "StartingIndex"), out var s) ? s : 0;
    int req = int.TryParse(XmlArg(body, "RequestedCount"), out var rc) ? rc : 0;
    if (req <= 0) req = int.MaxValue;

    var didl = new StringBuilder();
    didl.Append(@"<DIDL-Lite xmlns=""urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"" xmlns:dc=""http://purl.org/dc/elements/1.1/"" xmlns:upnp=""urn:schemas-upnp-org:metadata-1-0/upnp/"" xmlns:dlna=""urn:schemas-dlna-org:metadata-1-0/"">");

    int total, returned = 0;
    string b = BaseUrl(ctx.Request);

    if (flag == "BrowseMetadata")
    {
        AppendContainerSelf(didl, library, objectId, opts.Name);
        total = 1; returned = 1;
    }
    else // BrowseDirectChildren
    {
        var (folders, files) = library.Children(objectId);
        total = folders.Count + files.Count;
        var slice = folders.Select(f => (path: f, dir: true)).Concat(files.Select(f => (path: f, dir: false)))
                           .Skip(start).Take(req).ToList();
        // Warm metadata for this page in parallel so header reads overlap instead of
        // serializing (critical over the laptop SMB symlinks); each read is bounded.
        var pageFiles = slice.Where(x => !x.dir).Select(x => x.path).ToList();
        if (pageFiles.Count > 1)
            try { Parallel.ForEach(pageFiles, new ParallelOptions { MaxDegreeOfParallelism = 8 }, f => { try { library.Meta(f); } catch { } }); } catch { }
        foreach (var (path, dir) in slice)
        {
            if (dir) AppendFolder(didl, library, objectId, path);
            else AppendVideo(didl, library, objectId, path, b);
            returned++;
        }
    }
    didl.Append("</DIDL-Lite>");

    string resp =
$@"<?xml version=""1.0""?>
<s:Envelope xmlns:s=""http://schemas.xmlsoap.org/soap/envelope/"" s:encodingStyle=""http://schemas.xmlsoap.org/soap/encoding/"">
 <s:Body>
  <u:BrowseResponse xmlns:u=""urn:schemas-upnp-org:service:ContentDirectory:1"">
   <Result>{Esc(didl.ToString())}</Result>
   <NumberReturned>{returned}</NumberReturned>
   <TotalMatches>{total}</TotalMatches>
   <UpdateID>1</UpdateID>
  </u:BrowseResponse>
 </s:Body>
</s:Envelope>";
    return Results.Content(resp, "text/xml; charset=\"utf-8\"");
});

// ConnectionManager: enough to satisfy clients that query it.
app.MapPost("/cm/control", (HttpContext ctx) =>
{
    string resp =
@"<?xml version=""1.0""?>
<s:Envelope xmlns:s=""http://schemas.xmlsoap.org/soap/envelope/"" s:encodingStyle=""http://schemas.xmlsoap.org/soap/encoding/"">
 <s:Body><u:GetProtocolInfoResponse xmlns:u=""urn:schemas-upnp-org:service:ConnectionManager:1"">
  <Source>http-get:*:video/x-matroska:*,http-get:*:video/mp4:*,http-get:*:video/webm:*,http-get:*:image/jpeg:*</Source>
  <Sink></Sink>
 </u:GetProtocolInfoResponse></s:Body>
</s:Envelope>";
    return Results.Content(resp, "text/xml; charset=\"utf-8\"");
});

// ── Media streaming (full Range support) ─────────────────────────────────────
// Two shapes: /media/{id} and /media/{id}/{name}. The trailing filename is what
// SKYBOX needs — it derives the container/format and matches subtitles from the
// URL's extension, and without it FillPlayInfoAsync throws.
IResult ServeMedia(string id)
{
    if (!library.TryPath(id, out var path) || !File.Exists(path)) return Results.NotFound();
    // Serve the real target (symlinks report length 0, which breaks range streaming).
    var real = Library.RealPath(path);
    // A recording still being written is streamed live (no fixed length, follows growth).
    if (Library.IsLive(path)) return new LiveFileResult(real, ContentType(path));
    return Results.File(real, ContentType(path), enableRangeProcessing: true);
}
// GET and HEAD: some players (and SKYBOX's FillPlayInfoAsync) send a HEAD to probe
// content-type/length before streaming; a 405 there reads as "can't play".
// Results.File already answers HEAD with headers-only (no body).
app.MapMethods("/media/{id}", new[] { "GET", "HEAD" }, (string id) => ServeMedia(id));
app.MapMethods("/media/{id}/{name}", new[] { "GET", "HEAD" }, (string id, string name) => ServeMedia(id));

// ── Thumbnail (embedded cover.jpg) ───────────────────────────────────────────
app.MapMethods("/thumb/{id}", new[] { "GET", "HEAD" }, (string id) =>
{
    if (!library.TryPath(id, out var path)) return Results.NotFound();
    var jpg = library.Cover(path);
    if (jpg == null) return Results.NotFound();
    return Results.File(jpg, "image/jpeg");
});

// ── Favorite (symlink into F:\Favorites) + hard delete ───────────────────────
// The headset mod calls these when you favorite/delete a video in SKYBOX.
app.MapGet("/favorite/{id}", (string id) =>
{
    if (!library.TryPath(id, out var path)) return Results.NotFound();
    var real = Library.RealPath(path);
    if (!File.Exists(real)) return Results.NotFound();
    try
    {
        Directory.CreateDirectory(FavoritesDir);
        // Name the link by model + file so favourites from different models don't collide.
        string model = Path.GetFileName(Path.GetDirectoryName(real) ?? "");
        string baseName = string.IsNullOrEmpty(model) ? Path.GetFileName(real) : $"{model} - {Path.GetFileName(real)}";
        string link = Path.Combine(FavoritesDir, baseName);
        for (int n = 2; File.Exists(link) && n < 100; n++)
            link = Path.Combine(FavoritesDir, $"{Path.GetFileNameWithoutExtension(baseName)} ({n}){Path.GetExtension(baseName)}");
        if (File.Exists(link)) return Results.Text("already favorited");
        try { File.CreateSymbolicLink(link, real); }        // preferred (needs admin/Dev Mode)
        catch { if (!CreateHardLink(link, real, IntPtr.Zero)) throw; }  // fallback: same-volume hardlink
        Console.WriteLine($"{DateTime.Now:HH:mm:ss} FAVORITE {link} -> {real}");
        return Results.Text("favorited");
    }
    catch (Exception e) { Console.WriteLine($"favorite failed: {e.Message}"); return Results.Problem(e.Message); }
});

app.MapGet("/delete/{id}", (string id) =>
{
    if (!library.TryPath(id, out var path)) return Results.NotFound();
    try
    {
        var real = Library.RealPath(path);
        bool any = false;
        if (File.Exists(real)) { File.Delete(real); any = true; }                 // the real content
        if (!string.Equals(real, path, StringComparison.OrdinalIgnoreCase) && File.Exists(path))
            { try { File.Delete(path); } catch { } }                              // and the symlink, if any
        Console.WriteLine($"{DateTime.Now:HH:mm:ss} DELETE {real}");
        return any ? Results.Text("deleted") : Results.NotFound();
    }
    catch (Exception e) { Console.WriteLine($"delete failed: {e.Message}"); return Results.Problem(e.Message); }
});

// ── Folder-management web UI ──────────────────────────────────────────────────
// Open http://<pc-ip>:<port>/ from any browser (PC or headset) to add/remove the
// folders this server shares. Changes apply instantly and persist across restarts.
app.MapGet("/", (HttpContext ctx) => Results.Content(
    AdminPage(library, opts.Name, localIp, opts.Port, ctx.Request.Query["err"].ToString()),
    "text/html; charset=utf-8"));

app.MapPost("/admin/add", async (HttpContext ctx) =>
{
    var form = await ctx.Request.ReadFormAsync();
    string path = form["path"].ToString();
    bool ok = library.AddRoot(path);
    return Results.Redirect(ok ? "/" : "/?err=" + Uri.EscapeDataString($"Not a folder: {path}"));
});

app.MapPost("/admin/remove", async (HttpContext ctx) =>
{
    var form = await ctx.Request.ReadFormAsync();
    library.RemoveRoot(form["path"].ToString());
    return Results.Redirect("/");
});

Console.WriteLine("Ready. Add it in SKYBOX → Network. Ctrl+C to stop.");

// Self-update: when a new build is staged as StreaDLNA.new.exe next to us, one host
// (whoever creates update.lock first) re-runs the "StreaDLNA" logon task, whose
// run-hosts.ps1 stops every host, swaps the exe in and restarts them all.
_ = Task.Run(async () =>
{
    var dir = AppContext.BaseDirectory;
    while (true)
    {
        await Task.Delay(TimeSpan.FromSeconds(20));
        try
        {
            if (!File.Exists(Path.Combine(dir, "StreaDLNA.new.exe"))) continue;
            var lockFile = Path.Combine(dir, "update.lock");
            if (File.Exists(lockFile) && DateTime.UtcNow - File.GetLastWriteTimeUtc(lockFile) > TimeSpan.FromMinutes(5)) File.Delete(lockFile);
            using (new FileStream(lockFile, FileMode.CreateNew)) { }
            Console.WriteLine($"{DateTime.Now:HH:mm:ss} update staged -> restarting hosts");
            System.Diagnostics.Process.Start(new System.Diagnostics.ProcessStartInfo("schtasks.exe", "/Run /TN StreaDLNA") { UseShellExecute = false, CreateNoWindow = true });
        }
        catch { }   // lock taken by another host / no task
    }
});
app.Run();
return 0;

// ── helpers ──────────────────────────────────────────────────────────────────
static IPAddress GetLocalIPv4()
{
    try
    {
        using var s = new Socket(AddressFamily.InterNetwork, SocketType.Dgram, ProtocolType.Udp);
        s.Connect("8.8.8.8", 65530);
        return ((IPEndPoint)s.LocalEndPoint).Address;
    }
    catch
    {
        foreach (var a in Dns.GetHostAddresses(Dns.GetHostName()))
            if (a.AddressFamily == AddressFamily.InterNetwork && !IPAddress.IsLoopback(a)) return a;
        return IPAddress.Loopback;
    }
}

static string Esc(string s) => System.Security.SecurityElement.Escape(s) ?? "";

// Self-contained folder-management page. Lists each shared root with a remove
// (trash) button, plus a box to add a new folder by path. No external assets.
static string AdminPage(Library lib, string name, IPAddress ip, int port, string err)
{
    var roots = lib.Roots;
    var sb = new StringBuilder();
    sb.Append("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">");
    sb.Append("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    sb.Append($"<title>{Esc(name)} · StreaDLNA</title>");
    sb.Append(@"<style>
:root{color-scheme:dark}
*{box-sizing:border-box}
body{margin:0;font:16px/1.5 system-ui,-apple-system,Segoe UI,Roboto,sans-serif;background:#0f1216;color:#e6e9ef;padding:24px 16px}
.wrap{max-width:760px;margin:0 auto}
h1{font-size:22px;margin:0 0 4px;display:flex;align-items:center;gap:10px}
.sub{color:#8b93a1;font-size:14px;margin:0 0 20px}
.sub code{background:#1b2027;padding:2px 6px;border-radius:6px;color:#b8c0cc}
.card{background:#171b21;border:1px solid #242a33;border-radius:12px;padding:8px;margin:0 0 18px}
.row{display:flex;align-items:center;gap:12px;padding:12px 10px;border-radius:9px}
.row+.row{border-top:1px solid #222831}
.row:hover{background:#1c222b}
.path{flex:1;min-width:0;word-break:break-all;font-family:ui-monospace,Consolas,monospace;font-size:14px}
.badge{font-size:11px;padding:2px 7px;border-radius:999px;background:#273142;color:#9fb2cc;white-space:nowrap}
.gone{background:#3a2326;color:#f2a7a7}
.rm{background:#2a1d1f;border:1px solid #5a2a2e;color:#f0a6a6;cursor:pointer;border-radius:8px;padding:7px 11px;font-size:14px}
.rm:hover{background:#3a2326}
.empty{padding:22px 10px;color:#8b93a1;text-align:center}
form.add{display:flex;gap:10px;margin:0}
form.add input[type=text]{flex:1;min-width:0;background:#0f1319;border:1px solid #2a313c;color:#e6e9ef;border-radius:9px;padding:11px 12px;font-size:15px;font-family:ui-monospace,Consolas,monospace}
form.add button{background:#1d6feb;border:0;color:#fff;border-radius:9px;padding:11px 18px;font-size:15px;cursor:pointer;font-weight:600}
form.add button:hover{background:#2a7bf0}
.err{background:#3a2326;border:1px solid #5a2a2e;color:#f2b8b8;padding:10px 14px;border-radius:9px;margin:0 0 16px;font-size:14px}
.hint{color:#6f7886;font-size:13px;margin:8px 2px 0}
label.lbl{display:block;color:#9aa3b2;font-size:13px;margin:0 2px 8px;text-transform:uppercase;letter-spacing:.04em}
</style></head><body><div class=""wrap"">");
    sb.Append($"<h1>📁 {Esc(name)}</h1>");
    sb.Append($"<p class=\"sub\">DLNA server on <code>{ip}:{port}</code> — shows up in SKYBOX → Network. Add or remove the folders it shares below.</p>");
    if (!string.IsNullOrEmpty(err))
        sb.Append($"<div class=\"err\">⚠ {Esc(err)}</div>");

    sb.Append("<label class=\"lbl\">Shared folders</label><div class=\"card\">");
    if (roots.Count == 0)
        sb.Append("<div class=\"empty\">No folders yet. Add one below.</div>");
    foreach (var r in roots)
    {
        bool exists = Directory.Exists(r);
        sb.Append("<div class=\"row\">");
        sb.Append($"<div class=\"path\">{Esc(r)}</div>");
        if (!exists) sb.Append("<span class=\"badge gone\">missing</span>");
        sb.Append("<form method=\"post\" action=\"/admin/remove\" style=\"margin:0\">");
        sb.Append($"<input type=\"hidden\" name=\"path\" value=\"{Esc(r)}\">");
        sb.Append("<button class=\"rm\" title=\"Remove\">🗑 Remove</button></form>");
        sb.Append("</div>");
    }
    sb.Append("</div>");

    sb.Append("<label class=\"lbl\">Add a folder</label>");
    sb.Append("<form class=\"add\" method=\"post\" action=\"/admin/add\">");
    sb.Append("<input type=\"text\" name=\"path\" placeholder=\"e.g.  F:\\StripChat VR\" autocomplete=\"off\" autofocus>");
    sb.Append("<button>Add</button></form>");
    sb.Append("<p class=\"hint\">Paste a full folder path from this PC. Symlinks and junctions are followed.</p>");

    sb.Append("</div></body></html>");
    return sb.ToString();
}

static string ContentType(string path) => Path.GetExtension(path).ToLowerInvariant() switch
{
    ".mkv" => "video/x-matroska",
    ".mp4" or ".m4v" => "video/mp4",
    ".webm" => "video/webm",
    ".mov" => "video/quicktime",
    ".avi" => "video/x-msvideo",
    ".ts" => "video/mp2t",
    _ => "application/octet-stream",
};

static string DlnaDuration(double sec)
{
    if (sec <= 0 || double.IsNaN(sec)) return "0:00:00";
    var t = TimeSpan.FromSeconds(sec);
    return $"{(int)t.TotalHours}:{t.Minutes:00}:{t.Seconds:00}";
}

static void AppendFolder(StringBuilder didl, Library lib, string parentId, string path)
{
    string id = lib.IdFor(path);
    didl.Append($@"<container id=""{id}"" parentID=""{parentId}"" restricted=""1"" searchable=""0"">");
    didl.Append($"<dc:title>{Esc(Path.GetFileName(path.TrimEnd('\\', '/')))}</dc:title>");
    didl.Append("<upnp:class>object.container.storageFolder</upnp:class>");
    didl.Append("</container>");
}

static void AppendContainerSelf(StringBuilder didl, Library lib, string id, string rootName)
{
    string title = lib.IsRoot(id) ? rootName
                 : (lib.TryPath(id, out var p) ? Path.GetFileName(p.TrimEnd('\\', '/')) : "?");
    string parent = lib.ParentId(id);
    didl.Append($@"<container id=""{id}"" parentID=""{parent}"" restricted=""1"" searchable=""0"">");
    didl.Append($"<dc:title>{Esc(title)}</dc:title>");
    didl.Append("<upnp:class>object.container.storageFolder</upnp:class>");
    didl.Append("</container>");
}

static void AppendVideo(StringBuilder didl, Library lib, string parentId, string path, string baseUrl)
{
    // Versioned id (path + mtime + size): a re-recorded file at the same path gets
    // a new id and new thumb/media URLs, so SKYBOX can't show a stale thumbnail.
    string id = lib.ItemId(path);
    var info = lib.Meta(path);
    // Clean title: the real name only. No appended format labels.
    string title = Path.GetFileNameWithoutExtension(path);
    // Live recordings: no size (it's still growing) and duration = time since it started.
    bool live = Library.IsLive(path);
    long size = 0; try { size = new FileInfo(Library.RealPath(path)).Length; } catch { }   // live: size so far (snapshot)
    double durSec = info.DurationSec;
    if (live) try { durSec = (DateTime.UtcNow - File.GetCreationTimeUtc(Library.RealPath(path))).TotalSeconds; } catch { }
    string res = (info.Width > 0 && info.Height > 0) ? $@" resolution=""{info.Width}x{info.Height}""" : "";
    string dur = durSec > 0 ? $@" duration=""{DlnaDuration(durSec)}""" : "";

    didl.Append($@"<item id=""{id}"" parentID=""{parentId}"" restricted=""1"">");
    didl.Append($"<dc:title>{Esc(title)}</dc:title>");
    didl.Append("<upnp:class>object.item.videoItem</upnp:class>");
    // The recording's own date (so SKYBOX shows a real date, not blank/grey).
    didl.Append($"<dc:date>{RecordingDate(path):yyyy-MM-ddTHH:mm:ss}</dc:date>");
    // Always advertise a thumbnail URL; /thumb resolves it lazily (embedded cover,
    // sidecar, movie poster, or an ffmpeg frame). We do NOT read the cover here —
    // doing so per-file made Browse crawl (esp. over the laptop SMB symlinks) and
    // SKYBOX would just spin "loading".
    {
        // ?r= bumps when poster logic changes, so SKYBOX drops thumbnails it cached from older (wrong) lookups.
        string thumb = $"{baseUrl}/thumb/{id}?r=2";
        didl.Append($@"<upnp:albumArtURI dlna:profileID=""JPEG_TN"">{Esc(thumb)}</upnp:albumArtURI>");
        didl.Append($"<upnp:icon>{Esc(thumb)}</upnp:icon>");
    }
    string protocolInfo = $"http-get:*:{ContentType(path)}:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";
    // The advertised stream filename carries the SKYBOX VR keyword (e.g. LR_180_FISHEYE)
    // so SKYBOX projects VR files correctly. SKYBOX reads this from the URL but shows
    // dc:title to the user, so the keyword never appears as the on-screen name.
    string vrTag = Library.SkyboxVrTag(info);
    string displayName = vrTag.Length > 0
        ? $"{Path.GetFileNameWithoutExtension(path)}_{vrTag}{Path.GetExtension(path)}"
        : Path.GetFileName(path);
    string fname = Uri.EscapeDataString(displayName);
    // ?live=1 tells the headset mod this recording is still growing (auto-resync near the end).
    didl.Append($@"<res protocolInfo=""{protocolInfo}""{(size > 0 ? $@" size=""{size}""" : "")}{dur}{res}>{Esc($"{baseUrl}/media/{id}/{fname}{(live ? "?live=1" : "")}")}</res>");
    didl.Append("</item>");
}

// The recording's date: parsed from the StreaMonitor folder layout
// (<model>/<year>/<Month>/<day>.mkv) when present, else the file's timestamp.
static DateTime RecordingDate(string path)
{
    try
    {
        var parts = path.Split('\\', '/');
        int year = 0, yi = -1;
        for (int i = 0; i < parts.Length; i++)
            if (parts[i].Length == 4 && int.TryParse(parts[i], out var y) && y >= 1990 && y <= 2100) { year = y; yi = i; }
        if (year > 0)
        {
            int month = 0;
            for (int i = yi + 1; i < parts.Length && month == 0; i++) month = MonthFromName(parts[i]);
            if (month > 0)
            {
                int day = 1;
                var dm = System.Text.RegularExpressions.Regex.Match(Path.GetFileNameWithoutExtension(path), @"^\d{1,2}");
                if (dm.Success && int.TryParse(dm.Value, out var d) && d >= 1 && d <= 31) day = d;
                day = Math.Min(day, DateTime.DaysInMonth(year, month));
                var t = File.GetLastWriteTime(path);
                return new DateTime(year, month, day, t.Hour, t.Minute, t.Second);
            }
        }
    }
    catch { }
    try { return File.GetLastWriteTime(path); } catch { return DateTime.Now; }
}

static int MonthFromName(string s)
{
    if (string.IsNullOrEmpty(s)) return 0;
    s = s.Trim().ToLowerInvariant();
    string[] full = { "january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december" };
    for (int i = 0; i < 12; i++) if (s == full[i] || s == full[i].Substring(0, 3)) return i + 1;
    return 0;
}

static string XmlArg(string xml, string tag)
{
    // tolerant: handles namespaced/un-namespaced element names
    int i = xml.IndexOf("<" + tag, StringComparison.Ordinal);
    if (i < 0) { i = xml.IndexOf(":" + tag, StringComparison.Ordinal); if (i < 0) return null; i = xml.LastIndexOf('<', i); }
    int gt = xml.IndexOf('>', i); if (gt < 0) return null;
    int close = xml.IndexOf("</", gt, StringComparison.Ordinal); if (close < 0) return null;
    var val = xml.Substring(gt + 1, close - gt - 1).Trim();
    return System.Net.WebUtility.HtmlDecode(val);
}

static string SoapArg(string soapAction, string body) =>
    (soapAction ?? "") + " " + (body.Contains("Browse") ? "Browse" : "");

static IResult SoapFault(HttpContext ctx, int code, string msg)
{
    string resp =
$@"<?xml version=""1.0""?>
<s:Envelope xmlns:s=""http://schemas.xmlsoap.org/soap/envelope/""><s:Body><s:Fault>
<faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>
<detail><UPnPError xmlns=""urn:schemas-upnp-org:control-1-0""><errorCode>{code}</errorCode><errorDescription>{msg}</errorDescription></UPnPError></detail>
</s:Fault></s:Body></s:Envelope>";
    return Results.Content(resp, "text/xml; charset=\"utf-8\"");
}

// Streams a file that is still being recorded: shared read (the recorder keeps it open
// for writing), no Content-Length, and keeps following the file as it grows until the
// recorder has stopped writing for 30s. Range "bytes=N-" starts at N (unknown total "/*").
sealed class LiveFileResult : IResult
{
    readonly string path, type;
    public LiveFileResult(string path, string type) { this.path = path; this.type = type; }

    public async Task ExecuteAsync(HttpContext ctx)
    {
        var m = System.Text.RegularExpressions.Regex.Match(ctx.Request.Headers.Range.ToString(), @"bytes\s*=\s*(\d+)-");
        long start = m.Success ? long.Parse(m.Groups[1].Value) : 0;
        FileStream fs;
        try { fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete, 1 << 16, true); }
        catch { ctx.Response.StatusCode = 404; return; }
        await using (fs)
        {
            // Live follow with a FIXED advertised size: SKYBOX/FFmpeg reject unknown-size
            // streams ("/*" parses as size 0 -> "File ended prematurely"), so advertise the
            // current size + a big headroom and keep feeding new footage as it's written.
            // The size is a constant (not cur-based) so every request agrees on it and on
            // where the virtual Cues live (last GB, see MkvLiveHeader).
            long cur = fs.Length, total = MkvLiveHeader.LiveTotal;
            if (start >= MkvLiveHeader.CuesAt)
            {
                // The seek index, generated from the clusters recorded so far, followed by a
                // Void element covering the rest of the advertised size (valid EBML if the
                // player reads past the Cues). Then a bit of padding, and the connection is
                // left open until the player drops it: aborting right away resets the socket
                // and discards the Cues still in flight (SKYBOX: "Read error at pos").
                var cues = MkvLiveHeader.BuildCues(path, fs);
                long voidAt = MkvLiveHeader.CuesAt + cues.Length + 9;
                var virt = new byte[cues.Length + 9];
                cues.CopyTo(virt, 0);
                virt[cues.Length] = 0xEC; virt[cues.Length + 1] = 0x01;
                for (int s = 0; s < 7; s++) virt[cues.Length + 2 + s] = (byte)((total - voidAt) >> (48 - 8 * s));
                long off = start - MkvLiveHeader.CuesAt;
                ctx.Response.ContentType = type;
                ctx.Response.StatusCode = 206;
                ctx.Response.ContentLength = total - start;
                ctx.Response.Headers["Content-Range"] = $"bytes {start}-{total - 1}/{total}";
                if (HttpMethods.IsHead(ctx.Request.Method)) return;
                try
                {
                    if (off < virt.Length) await ctx.Response.Body.WriteAsync(virt.AsMemory((int)off), ctx.RequestAborted);
                    var zeros = new byte[256 * 1024];
                    for (int z = 0; z < 8; z++) await ctx.Response.Body.WriteAsync(zeros, ctx.RequestAborted);
                    await ctx.Response.Body.FlushAsync(ctx.RequestAborted);
                    await Task.Delay(TimeSpan.FromSeconds(30), ctx.RequestAborted);
                }
                catch (OperationCanceledException) { }
                catch (IOException) { }
                ctx.Abort();
                return;
            }
            // a seek past what's recorded waits (briefly) for the recorder to get there
            for (int w = 0; start >= cur && w < 40; w++) { await Task.Delay(500, ctx.RequestAborted); cur = fs.Length; }
            if (start >= cur) { ctx.Response.StatusCode = 416; ctx.Response.Headers["Content-Range"] = $"bytes */{total}"; return; }
            fs.Seek(start, SeekOrigin.Begin);
            ctx.Response.ContentType = type;
            ctx.Response.Headers["Accept-Ranges"] = "bytes";
            ctx.Response.ContentLength = total - start;
            if (m.Success) { ctx.Response.StatusCode = 206; ctx.Response.Headers["Content-Range"] = $"bytes {start}-{total - 1}/{total}"; }
            else ctx.Response.StatusCode = 200;
            if (HttpMethods.IsHead(ctx.Request.Method)) return;

            // Header part: give the player a duration ("elapsed so far") so it shows a timeline.
            if (start < 65536 && cur > 0)
            {
                var hb = new byte[(int)Math.Min(cur, 65536)];
                fs.Seek(0, SeekOrigin.Begin);
                int hn = 0, r;
                while (hn < hb.Length && (r = await fs.ReadAsync(hb.AsMemory(hn), ctx.RequestAborted)) > 0) hn += r;
                double secs = 0;
                try { secs = (DateTime.UtcNow - File.GetCreationTimeUtc(path)).TotalSeconds; } catch { }
                if (secs > 0) MkvLiveHeader.PatchDuration(hb, hn, secs);
                MkvLiveHeader.PatchSeekHead(hb, hn);
                if (start < hn) await ctx.Response.Body.WriteAsync(hb.AsMemory((int)start, hn - (int)start), ctx.RequestAborted);
                fs.Seek(Math.Max(start, hn), SeekOrigin.Begin);
            }

            var buf = new byte[256 * 1024];
            var ct = ctx.RequestAborted;
            try
            {
                var idle = System.Diagnostics.Stopwatch.StartNew();
                while (!ct.IsCancellationRequested)
                {
                    int n = await fs.ReadAsync(buf, ct);
                    if (n > 0) { await ctx.Response.Body.WriteAsync(buf.AsMemory(0, n), ct); idle.Restart(); continue; }
                    if (idle.Elapsed.TotalSeconds > 30) break;      // recorder stopped -> end of stream
                    await ctx.Response.Body.FlushAsync(ct);
                    await Task.Delay(400, ct);                      // at the live edge: wait for new footage
                }
                ctx.Abort();   // close cleanly-short of the advertised size (recording finished)
            }
            catch (OperationCanceledException) { }               // player closed / seeked
            catch (IOException) { }
        }
    }
}

// While FFmpeg's MKV muxer is still recording, Segment/Info has no Duration but reserves
// Void padding. Rewrite Info in place (same total byte size, so no later offset moves):
// Duration(float32, TimecodeScale units) + the original non-void children + leftover Void.
static class MkvLiveHeader
{
    // Advertised size of a live stream (1 TB) and the virtual offset of its Cues (last GB).
    public const long LiveTotal = 1L << 40, CuesAt = LiveTotal - (1L << 30);

    // A live recording has no Cues, so the player seeks by reading linearly (stalls).
    // Turn the reserved Void after the Segment header into a SeekHead pointing at a
    // virtual Cues element at CuesAt; FFmpeg fetches it on the first seek and
    // BuildCues answers with an index of every cluster recorded so far.
    public static void PatchSeekHead(byte[] b, int n)
    {
        try
        {
            int i = 0;
            if (!Id(b, n, ref i, out uint id) || id != 0x1A45DFA3 || !Size(b, n, ref i, out long sz) || sz < 0) return;
            i += (int)sz;
            if (!Id(b, n, ref i, out id) || id != 0x18538067 || !Size(b, n, ref i, out sz)) return;
            int segStart = i;
            while (i < n - 8)
            {
                int es = i;
                if (!Id(b, n, ref i, out id) || !Size(b, n, ref i, out sz) || sz < 0) return;
                if (id == 0x1F43B675 || id == 0x114D9B74) return;               // clusters / already has a SeekHead
                i += (int)sz;
                if (id != 0xEC || i > n) continue;
                int len = i - es;                                               // whole Void element
                const int body = 21;                                            // one Seek entry
                int sizeLen = len - 5 - body == 1 ? 2 : 1;                      // never leave a 1-byte gap
                int fill = len - 4 - sizeLen - body;
                if (fill < 0 || fill == 1) continue;
                var o = new List<byte>(len) { 0x11, 0x4D, 0x9B, 0x74 };
                if (sizeLen == 1) o.Add(0x80 | body); else { o.Add(0x40); o.Add(body); }
                o.AddRange(new byte[] { 0x4D, 0xBB, 0x80 | 18, 0x53, 0xAB, 0x84, 0x1C, 0x53, 0xBB, 0x6B, 0x53, 0xAC, 0x88 });
                long rel = CuesAt - segStart;
                for (int s = 56; s >= 0; s -= 8) o.Add((byte)(rel >> s));
                if (fill >= 2 && fill - 2 <= 126) { o.Add(0xEC); o.Add((byte)(0x80 | (fill - 2))); for (int x = 0; x < fill - 2; x++) o.Add(0); }
                else if (fill > 128) { o.Add(0xEC); o.Add((byte)(0x40 | ((fill - 3) >> 8))); o.Add((byte)(fill - 3)); for (int x = 0; x < fill - 3; x++) o.Add(0); }
                if (o.Count == len) o.CopyTo(b, es);
                return;
            }
        }
        catch { }
    }

    sealed class ClusterIndex { public long Next = -1, SegStart; public int Track = 1; public readonly List<(ulong tc, long rel)> Points = new(); }
    static readonly System.Collections.Concurrent.ConcurrentDictionary<string, ClusterIndex> indexes = new(StringComparer.OrdinalIgnoreCase);

    // Cues element for every complete cluster written so far (scanned incrementally).
    public static byte[] BuildCues(string path, FileStream fs)
    {
        var ix = indexes.GetOrAdd(path, _ => new ClusterIndex());
        lock (ix)
        {
            try
            {
                long len = fs.Length;
                const int H = 32;
                var hdr = new byte[H];
                if (ix.Next < 0)
                {
                    var hb = new byte[(int)Math.Min(len, 65536)];
                    fs.Seek(0, SeekOrigin.Begin);
                    int hn = 0, r;
                    while (hn < hb.Length && (r = fs.Read(hb, hn, hb.Length - hn)) > 0) hn += r;
                    int i = 0;
                    if (!Id(hb, hn, ref i, out uint id) || id != 0x1A45DFA3 || !Size(hb, hn, ref i, out long sz) || sz < 0) return Array.Empty<byte>();
                    i += (int)sz;
                    if (!Id(hb, hn, ref i, out id) || id != 0x18538067 || !Size(hb, hn, ref i, out sz)) return Array.Empty<byte>();
                    ix.SegStart = ix.Next = i;
                    ix.Track = VideoTrack(hb, hn, i);
                }
                while (ix.Next + H <= len)
                {
                    fs.Seek(ix.Next, SeekOrigin.Begin);
                    if (fs.Read(hdr, 0, H) < H) break;
                    int i = 0;
                    if (!Id(hdr, H, ref i, out uint id) || !Size(hdr, H, ref i, out long sz) || sz < 0) break;   // in-progress cluster
                    if (ix.Next + i + sz > len) break;
                    if (id == 0x1F43B675)
                    {
                        int k = i;
                        uint cid; long tsz;
                        // Timecode is usually first, but the recorder puts a CRC-32 (BF) / Void before it
                        while (Id(hdr, H, ref k, out cid) && (cid == 0xBF || cid == 0xEC) && Size(hdr, H, ref k, out tsz) && tsz >= 0) k += (int)tsz;
                        if (cid == 0xE7 && Size(hdr, H, ref k, out tsz) && tsz is > 0 and <= 8 && k + tsz <= H)
                        {
                            ulong tc = 0;
                            for (int x = 0; x < tsz; x++) tc = (tc << 8) | hdr[k + x];
                            ix.Points.Add((tc, ix.Next - ix.SegStart));
                        }
                    }
                    ix.Next += i + sz;
                }
            }
            catch (Exception e) { Console.WriteLine($"cues {Path.GetFileName(path)}: {e.GetType().Name} {e.Message}"); }
            Console.WriteLine($"cues {Path.GetFileName(path)}: {ix.Points.Count} clusters, scanned to {ix.Next}");

            // Cues { CuePoint { CueTime, CueTrackPositions { CueTrack, CueClusterPosition } } }
            var body = new List<byte>(ix.Points.Count * 27 + 12);
            foreach (var (tc, rel) in ix.Points)
            {
                body.AddRange(new byte[] { 0xBB, 0x80 | 25, 0xB3, 0x88 });
                for (int s = 56; s >= 0; s -= 8) body.Add((byte)(tc >> s));
                body.AddRange(new byte[] { 0xB7, 0x80 | 13, 0xF7, 0x81, (byte)ix.Track, 0xF1, 0x88 });
                for (int s = 56; s >= 0; s -= 8) body.Add((byte)(rel >> s));
            }
            var o = new List<byte>(body.Count + 12) { 0x1C, 0x53, 0xBB, 0x6B, 0x01 };
            for (int s = 48; s >= 0; s -= 8) o.Add((byte)((long)body.Count >> s));
            o.AddRange(body);
            return o.ToArray();
        }
    }

    // Track number of the first video track (TrackType 1) in the header.
    static int VideoTrack(byte[] b, int n, int i)
    {
        try
        {
            while (i < n - 8)
            {
                if (!Id(b, n, ref i, out uint id) || !Size(b, n, ref i, out long sz) || sz < 0) break;
                if (id == 0x1F43B675) break;
                if (id != 0x1654AE6B) { i += (int)sz; continue; }
                int te = i + (int)sz;
                while (i < te)
                {
                    if (!Id(b, n, ref i, out uint eid) || !Size(b, n, ref i, out long esz) || esz < 0) break;
                    int ee = i + (int)esz; long num = 0, type = 0;
                    while (i < ee)
                    {
                        if (!Id(b, n, ref i, out uint cid) || !Size(b, n, ref i, out long csz) || csz < 0) break;
                        long v = 0;
                        if (csz <= 8) for (int x = 0; x < csz; x++) v = (v << 8) | b[i + x];
                        if (cid == 0xD7) num = v; else if (cid == 0x83) type = v;
                        i += (int)csz;
                    }
                    i = ee;
                    if (eid == 0xAE && type == 1 && num is > 0 and < 128) return (int)num;
                }
                break;
            }
        }
        catch { }
        return 1;
    }

    public static void PatchDuration(byte[] b, int n, double seconds)
    {
        try
        {
            int i = 0;
            if (!Id(b, n, ref i, out uint id) || id != 0x1A45DFA3 || !Size(b, n, ref i, out long sz) || sz < 0) return;
            i += (int)sz;
            if (!Id(b, n, ref i, out id) || id != 0x18538067 || !Size(b, n, ref i, out sz)) return;
            while (i < n - 8)
            {
                if (!Id(b, n, ref i, out id) || !Size(b, n, ref i, out sz) || sz < 0) return;
                if (id == 0x1F43B675) return;                                   // clusters: no Info found
                if (id != 0x1549A966) { i += (int)sz; continue; }
                int ds = i, de = i + (int)sz;
                if (de > n) return;
                var keep = new List<(int s, int e)>();
                int voids = 0; bool hasDur = false; ulong scale = 1000000;
                for (int k = ds; k < de;)
                {
                    int cs = k;
                    if (!Id(b, n, ref k, out uint cid) || !Size(b, n, ref k, out long csz) || csz < 0) return;
                    int vs = k; k += (int)csz;
                    if (k > de) return;
                    if (cid == 0xEC) { voids += k - cs; continue; }
                    if (cid == 0x4489) hasDur = true;
                    if (cid == 0x2AD7B1) { scale = 0; for (int x = vs; x < k; x++) scale = (scale << 8) | b[x]; }
                    keep.Add((cs, k));
                }
                int fill = voids - 7;
                if (hasDur || fill < 0 || fill == 1 || fill > 128 || scale == 0) return;
                var o = new List<byte>(de - ds) { 0x44, 0x89, 0x84 };
                var fb = BitConverter.GetBytes((float)(seconds * 1e9 / scale));
                if (BitConverter.IsLittleEndian) Array.Reverse(fb);
                o.AddRange(fb);
                foreach (var (s, e) in keep) for (int x = s; x < e; x++) o.Add(b[x]);
                if (fill >= 2) { o.Add(0xEC); o.Add((byte)(0x80 | (fill - 2))); for (int x = 0; x < fill - 2; x++) o.Add(0); }
                if (o.Count == de - ds) o.CopyTo(b, ds);
                return;
            }
        }
        catch { }
    }

    static bool Id(byte[] b, int n, ref int i, out uint id)
    {
        id = 0;
        if (i >= n) return false;
        int len = b[i] >= 0x80 ? 1 : b[i] >= 0x40 ? 2 : b[i] >= 0x20 ? 3 : b[i] >= 0x10 ? 4 : 0;
        if (len == 0 || i + len > n) return false;
        for (int k = 0; k < len; k++) id = (id << 8) | b[i + k];
        i += len;
        return true;
    }

    static bool Size(byte[] b, int n, ref int i, out long size)
    {
        size = 0;
        if (i >= n) return false;
        int len = 1, mask = 0x80;
        while (len <= 8 && (b[i] & mask) == 0) { mask >>= 1; len++; }
        if (len > 8 || i + len > n) return false;
        long v = b[i] & (mask - 1);
        bool ones = v == mask - 1;
        for (int k = 1; k < len; k++) { v = (v << 8) | b[i + k]; if (b[i + k] != 0xFF) ones = false; }
        i += len;
        size = ones ? -1 : v;                                                    // -1 = unknown (live Segment)
        return true;
    }
}

static partial class Program
{
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateHardLink(string lpFileName, string lpExistingFileName, IntPtr lpSecurityAttributes);

    const string ContentDirectoryScpd =
@"<?xml version=""1.0""?>
<scpd xmlns=""urn:schemas-upnp-org:service-1-0"">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <actionList>
  <action><name>Browse</name><argumentList>
   <argument><name>ObjectID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ObjectID</relatedStateVariable></argument>
   <argument><name>BrowseFlag</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_BrowseFlag</relatedStateVariable></argument>
   <argument><name>Filter</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Filter</relatedStateVariable></argument>
   <argument><name>StartingIndex</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Index</relatedStateVariable></argument>
   <argument><name>RequestedCount</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
   <argument><name>SortCriteria</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_SortCriteria</relatedStateVariable></argument>
   <argument><name>Result</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Result</relatedStateVariable></argument>
   <argument><name>NumberReturned</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
   <argument><name>TotalMatches</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
   <argument><name>UpdateID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_UpdateID</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetSearchCapabilities</name><argumentList><argument><name>SearchCaps</name><direction>out</direction><relatedStateVariable>SearchCapabilities</relatedStateVariable></argument></argumentList></action>
  <action><name>GetSortCapabilities</name><argumentList><argument><name>SortCaps</name><direction>out</direction><relatedStateVariable>SortCapabilities</relatedStateVariable></argument></argumentList></action>
  <action><name>GetSystemUpdateID</name><argumentList><argument><name>Id</name><direction>out</direction><relatedStateVariable>SystemUpdateID</relatedStateVariable></argument></argumentList></action>
 </actionList>
 <serviceStateTable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_ObjectID</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_Result</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_BrowseFlag</name><dataType>string</dataType><allowedValueList><allowedValue>BrowseMetadata</allowedValue><allowedValue>BrowseDirectChildren</allowedValue></allowedValueList></stateVariable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_Filter</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_SortCriteria</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_Index</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_Count</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>A_ARG_TYPE_UpdateID</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>SearchCapabilities</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents=""no""><name>SortCapabilities</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents=""yes""><name>SystemUpdateID</name><dataType>ui4</dataType></stateVariable>
 </serviceStateTable>
</scpd>";

    const string ConnectionManagerScpd =
@"<?xml version=""1.0""?>
<scpd xmlns=""urn:schemas-upnp-org:service-1-0"">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <actionList>
  <action><name>GetProtocolInfo</name><argumentList>
   <argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
   <argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
  </argumentList></action>
 </actionList>
 <serviceStateTable>
  <stateVariable sendEvents=""yes""><name>SourceProtocolInfo</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents=""yes""><name>SinkProtocolInfo</name><dataType>string</dataType></stateVariable>
 </serviceStateTable>
</scpd>";
}
