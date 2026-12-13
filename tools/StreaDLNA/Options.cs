namespace StreaDLNA;

// Command-line options. Everything has a sane default so `StreaDLNA.exe` with no
// args Just Works on this machine; override per-deployment as needed.
public sealed class Options
{
    public int Port = 8200;                 // HTTP (device description, SOAP, media)
    public string Name = "StreaMonitor";    // friendly name shown in SKYBOX's Network tab
    public List<string> Roots = new();      // folders to expose (each a top-level container)
    public bool Verbose = false;
    public bool RootsFromCli = false;       // true if --root/bare-path given (CLI overrides saved config)
    public bool Posters = false;            // fetch real movie posters as thumbnails (default: on for a "Movies" host)

    public static Options Parse(string[] args)
    {
        var o = new Options();
        bool postersSet = false;
        for (int i = 0; i < args.Length; i++)
        {
            string a = args[i];
            string Next() => (i + 1 < args.Length) ? args[++i] : "";
            switch (a)
            {
                case "--port": case "-p": int.TryParse(Next(), out o.Port); break;
                case "--name": case "-n": o.Name = Next(); break;
                case "--root": case "-r": o.Roots.Add(Next()); o.RootsFromCli = true; break;
                case "--verbose": case "-v": o.Verbose = true; break;
                case "--posters": o.Posters = true; postersSet = true; break;
                case "--no-posters": o.Posters = false; postersSet = true; break;
                default:
                    // bare path argument -> a root
                    if (!a.StartsWith("-") && (Directory.Exists(a))) { o.Roots.Add(a); o.RootsFromCli = true; }
                    break;
            }
        }

        // Default roots: the StreaMonitor library locations on this box. Only the
        // ones that actually exist are kept so missing drives don't break startup.
        // Only the default "StreaMonitor" host seeds these; a custom host (e.g.
        // "Movies") starts empty and is filled via the web UI.
        if (o.Roots.Count == 0 && o.Name == "StreaMonitor")
        {
            foreach (var d in new[]
            {
                @"F:\StripChat",
                @"F:\Stripchat VR",
                Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory), "StreaMonitor"),
            })
                if (Directory.Exists(d)) o.Roots.Add(d);
        }
        o.Roots = o.Roots.Where(Directory.Exists).Distinct(StringComparer.OrdinalIgnoreCase).ToList();

        // Movie-poster lookup defaults ON for a host whose name looks like a movie
        // library; override with --posters / --no-posters.
        if (!postersSet) o.Posters = o.Name.IndexOf("movie", StringComparison.OrdinalIgnoreCase) >= 0;
        return o;
    }
}
