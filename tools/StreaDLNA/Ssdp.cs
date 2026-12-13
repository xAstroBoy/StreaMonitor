using System.Net;
using System.Net.Sockets;
using System.Text;

namespace StreaDLNA;

// Minimal, robust SSDP (UPnP discovery). Answers M-SEARCH and periodically
// multicasts ssdp:alive so clients (SKYBOX) list us without having to search.
// Deliberately tolerant: a bad packet or a down interface never throws out of
// the loop — reliability over completeness.
public sealed class Ssdp : IDisposable
{
    const string MCAST = "239.255.255.250";
    const int PORT = 1900;

    readonly string _location;   // http://ip:port/description.xml
    readonly string _usnBase;    // uuid:...
    readonly bool _verbose;
    readonly IPAddress _localIp;
    UdpClient _udp;
    CancellationTokenSource _cts;

    static readonly string[] Targets =
    {
        "upnp:rootdevice",
        "urn:schemas-upnp-org:device:MediaServer:1",
        "urn:schemas-upnp-org:service:ContentDirectory:1",
        "urn:schemas-upnp-org:service:ConnectionManager:1",
    };

    public Ssdp(IPAddress localIp, int httpPort, string uuid, bool verbose)
    {
        _localIp = localIp;
        _location = $"http://{localIp}:{httpPort}/description.xml";
        _usnBase = uuid;
        _verbose = verbose;
    }

    public void Start()
    {
        _cts = new CancellationTokenSource();
        _udp = new UdpClient(AddressFamily.InterNetwork);
        _udp.Client.SetSocketOption(SocketOptionLevel.Socket, SocketOptionName.ReuseAddress, true);
        _udp.Client.Bind(new IPEndPoint(IPAddress.Any, PORT));
        try { _udp.JoinMulticastGroup(IPAddress.Parse(MCAST), _localIp); } catch { }
        // Multi-NIC hosts (e.g. the laptop: wired 192.168.10.x link + Wi-Fi LAN) would
        // otherwise send NOTIFYs out the default adapter, never reaching the headset.
        try { _udp.Client.SetSocketOption(SocketOptionLevel.IP, SocketOptionName.MulticastInterface, _localIp.GetAddressBytes()); } catch { }
        _udp.Ttl = 4;

        _ = Task.Run(() => ReceiveLoop(_cts.Token));
        _ = Task.Run(() => AliveLoop(_cts.Token));
        Announce(alive: true);
    }

    async Task ReceiveLoop(CancellationToken ct)
    {
        while (!ct.IsCancellationRequested)
        {
            try
            {
                var res = await _udp.ReceiveAsync(ct);
                var text = Encoding.ASCII.GetString(res.Buffer);
                if (!text.StartsWith("M-SEARCH", StringComparison.OrdinalIgnoreCase)) continue;
                string st = HeaderValue(text, "ST") ?? "ssdp:all";
                foreach (var t in MatchTargets(st))
                    SendSearchResponse(res.RemoteEndPoint, t);
            }
            catch (OperationCanceledException) { break; }
            catch { /* keep looping no matter what */ }
        }
    }

    IEnumerable<string> MatchTargets(string st)
    {
        if (st == "ssdp:all") { foreach (var t in Targets) yield return t; yield return UuidTarget(); yield break; }
        if (st == _usnBase) { yield return UuidTarget(); yield break; }
        foreach (var t in Targets) if (t == st) { yield return t; yield break; }
    }

    string UuidTarget() => _usnBase;

    void SendSearchResponse(IPEndPoint to, string st)
    {
        string usn = st == "upnp:rootdevice" ? $"{_usnBase}::upnp:rootdevice"
                   : st == _usnBase ? _usnBase
                   : $"{_usnBase}::{st}";
        string msg =
            "HTTP/1.1 200 OK\r\n" +
            "CACHE-CONTROL: max-age=1800\r\n" +
            $"DATE: {DateTime.UtcNow:R}\r\n" +
            "EXT:\r\n" +
            $"LOCATION: {_location}\r\n" +
            "SERVER: Windows/10 UPnP/1.0 StreaDLNA/1.0\r\n" +
            $"ST: {st}\r\n" +
            $"USN: {usn}\r\n" +
            "\r\n";
        var b = Encoding.ASCII.GetBytes(msg);
        try { _udp.Send(b, b.Length, to); } catch { }
    }

    async Task AliveLoop(CancellationToken ct)
    {
        while (!ct.IsCancellationRequested)
        {
            try { await Task.Delay(TimeSpan.FromSeconds(60), ct); } catch { break; }
            Announce(alive: true);
        }
    }

    void Announce(bool alive)
    {
        var ep = new IPEndPoint(IPAddress.Parse(MCAST), PORT);
        foreach (var st in new[] { "upnp:rootdevice", _usnBase }.Concat(Targets).Distinct())
        {
            string usn = st == _usnBase ? _usnBase : $"{_usnBase}::{st}";
            string nts = alive ? "ssdp:alive" : "ssdp:byebye";
            var sb = new StringBuilder();
            sb.Append("NOTIFY * HTTP/1.1\r\n");
            sb.Append($"HOST: {MCAST}:{PORT}\r\n");
            sb.Append("CACHE-CONTROL: max-age=1800\r\n");
            sb.Append($"LOCATION: {_location}\r\n");
            sb.Append($"NT: {st}\r\n");
            sb.Append($"NTS: {nts}\r\n");
            sb.Append("SERVER: Windows/10 UPnP/1.0 StreaDLNA/1.0\r\n");
            sb.Append($"USN: {usn}\r\n\r\n");
            var b = Encoding.ASCII.GetBytes(sb.ToString());
            try { _udp.Send(b, b.Length, ep); } catch { }
        }
    }

    static string HeaderValue(string msg, string name)
    {
        foreach (var line in msg.Split("\r\n"))
        {
            int c = line.IndexOf(':');
            if (c > 0 && line.Substring(0, c).Trim().Equals(name, StringComparison.OrdinalIgnoreCase))
                return line.Substring(c + 1).Trim().Trim('"');
        }
        return null;
    }

    public void Dispose()
    {
        try { Announce(alive: false); } catch { }
        try { _cts?.Cancel(); } catch { }
        try { _udp?.Dispose(); } catch { }
    }
}
