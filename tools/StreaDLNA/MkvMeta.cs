using System;
using System.Collections.Generic;
using System.IO;
using System.Net.Http;
using System.Net.Http.Headers;
using System.Threading;
using System.Threading.Tasks;

namespace StreaDLNA
{
    // What we learn from a Matroska file's header without downloading the video.
    public sealed class MkvInfo
    {
        public int Width, Height;
        public double DurationSec;       // Segment Info Duration × TimecodeScale
        public int StereoMode = -1;      // Matroska StereoMode: 0 mono, 1 SBS (left first), 2 TB (right first), 3 TB (left first), 11 SBS (right first)…
        public int ProjectionType = -1;  // 0 rect, 1 equirect, 2 cubemap, 3 mesh
        public uint BoundLeft, BoundRight, BoundTop, BoundBottom; // equirect ProjectionPrivate (0.32 fixed point)
        public bool HasProjectionBounds;
        public long CoverOffset = -1;    // absolute file offset of the cover attachment payload
        public long CoverSize;
        public string CoverMime;
        public byte[] Cover;             // filled by ReadCoverAsync

        public override string ToString() =>
            $"{Width}x{Height} stereo={StereoMode} proj={ProjectionType}" +
            (HasProjectionBounds ? $" bounds(L{BoundLeft:X8} R{BoundRight:X8})" : "") +
            (CoverOffset >= 0 ? $" cover={CoverMime} {CoverSize}B@{CoverOffset}" : " no-cover");
    }

    // Minimal EBML/Matroska reader over HTTP Range requests (or a local stream).
    // Reads: EBML header → Segment → SeekHead → Info/Tracks/Attachments.
    // Typical cost: 2-4 requests of 64 KB, independent of the file size.
    public static class MkvMeta
    {
        const uint ID_EBML = 0x1A45DFA3, ID_SEGMENT = 0x18538067, ID_SEEKHEAD = 0x114D9B74, ID_SEEK = 0x4DBB,
                   ID_SEEKID = 0x53AB, ID_SEEKPOS = 0x53AC, ID_TRACKS = 0x1654AE6B, ID_TRACKENTRY = 0xAE,
                   ID_TRACKTYPE = 0x83, ID_VIDEO = 0xE0, ID_PIXW = 0xB0, ID_PIXH = 0xBA, ID_STEREO = 0x53B8,
                   ID_PROJECTION = 0x7670, ID_PROJTYPE = 0x7671, ID_PROJPRIVATE = 0x7672,
                   ID_ATTACHMENTS = 0x1941A469, ID_ATTACHEDFILE = 0x61A7, ID_FILENAME = 0x466E,
                   ID_FILEMIME = 0x4660, ID_FILEDATA = 0x465C, ID_CLUSTER = 0x1F43B675, ID_VOID = 0xEC,
                   ID_INFO = 0x1549A966, ID_TIMECODESCALE = 0x2AD7B1, ID_DURATION = 0x4489;

        static readonly HttpClient Http = new HttpClient { Timeout = TimeSpan.FromSeconds(8) };

        public delegate Task<byte[]> RangeReader(long offset, int count, CancellationToken ct);

        public static RangeReader HttpRanges(string url) => async (off, count, ct) =>
        {
            using var req = new HttpRequestMessage(HttpMethod.Get, url);
            req.Headers.Range = new RangeHeaderValue(off, off + count - 1);
            using var resp = await Http.SendAsync(req, HttpCompletionOption.ResponseHeadersRead, ct).ConfigureAwait(false);
            resp.EnsureSuccessStatusCode();
            var data = await resp.Content.ReadAsByteArrayAsync(ct).ConfigureAwait(false);
            // A server ignoring Range would send the whole file — refuse to buffer it
            if (resp.StatusCode != System.Net.HttpStatusCode.PartialContent && data.Length > count)
                Array.Resize(ref data, count);
            return data;
        };

        public static RangeReader FileRanges(string path) => (off, count, ct) =>
        {
            using var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite);
            fs.Position = off;
            var buf = new byte[count];
            int n = fs.Read(buf, 0, count);
            if (n < count) Array.Resize(ref buf, n);
            return Task.FromResult(buf);
        };

        public static async Task<MkvInfo> ReadAsync(RangeReader read, CancellationToken ct)
        {
            const int Chunk = 64 * 1024;
            var head = await read(0, Chunk, ct).ConfigureAwait(false);
            int p = 0;
            if (ReadId(head, ref p) != ID_EBML) return null;
            long ebmlSize = ReadSize(head, ref p);               // (not "p += ReadSize(ref p)": p is read before the call)
            p += (int)ebmlSize;                                  // skip EBML header body
            if (ReadId(head, ref p) != ID_SEGMENT) return null;
            ReadSize(head, ref p);
            long segData = p;                                     // SeekPosition values are relative to this

            var info = new MkvInfo();
            var seeks = new Dictionary<uint, long>();
            // Walk top-level elements in the first chunk until the first Cluster
            while (p < head.Length - 12)
            {
                int elemStart = p;
                uint id = ReadId(head, ref p);
                long size = ReadSize(head, ref p);
                if (id == 0 || size < 0) break;
                long end = p + size;
                if (id == ID_SEEKHEAD && end <= head.Length) ParseSeekHead(head, p, (int)end, seeks);
                else if (id == ID_INFO && end <= head.Length) ParseInfo(head, p, (int)end, info);
                else if (id == ID_TRACKS && end <= head.Length) ParseTracks(head, p, (int)end, info);
                else if (id == ID_ATTACHMENTS) await ParseAttachmentsAt(read, segData + 0, elemStart, ct, info, head).ConfigureAwait(false);
                else if (id == ID_CLUSTER) break;
                if (end > head.Length) break;
                p = (int)end;
            }

            // Tracks / Attachments that live outside the first chunk (e.g. after Cues) via SeekHead
            if (info.Width == 0 && seeks.TryGetValue(ID_TRACKS, out var tpos))
            {
                var buf = await read(segData + tpos, Chunk, ct).ConfigureAwait(false);
                int q = 0; ReadId(buf, ref q); long sz = ReadSize(buf, ref q);
                ParseTracks(buf, q, (int)Math.Min(buf.Length, q + sz), info);
            }
            if (info.CoverOffset < 0 && seeks.TryGetValue(ID_ATTACHMENTS, out var apos))
                await ParseAttachmentsAt(read, segData + apos, -1, ct, info, null).ConfigureAwait(false);
            return info;
        }

        public static async Task<byte[]> ReadCoverAsync(RangeReader read, MkvInfo info, CancellationToken ct)
        {
            if (info.CoverOffset < 0 || info.CoverSize <= 0 || info.CoverSize > 16 * 1024 * 1024) return null;
            info.Cover = await read(info.CoverOffset, (int)info.CoverSize, ct).ConfigureAwait(false);
            return info.Cover;
        }

        static async Task ParseAttachmentsAt(RangeReader read, long absOffset, int inHeadOffset, CancellationToken ct, MkvInfo info, byte[] head)
        {
            byte[] buf; long baseOff;
            if (inHeadOffset >= 0 && head != null) { buf = head; baseOff = 0; absOffset = inHeadOffset; }
            else { buf = await read(absOffset, 4096, ct).ConfigureAwait(false); baseOff = absOffset; absOffset = 0; }
            int p = (int)absOffset;
            if (ReadId(buf, ref p) != ID_ATTACHMENTS) return;
            long size = ReadSize(buf, ref p);
            long end = p + size;
            // Walk AttachedFile entries; only the small header part needs to be in buf
            while (p < Math.Min(end, buf.Length) - 8)
            {
                uint id = ReadId(buf, ref p);
                long sz = ReadSize(buf, ref p);
                if (id != ID_ATTACHEDFILE) { p += (int)sz; continue; }
                long fileEnd = p + sz;
                string name = null, mime = null;
                long dataOff = -1, dataSize = 0;
                while (p < fileEnd && p < buf.Length - 8)
                {
                    uint cid = ReadId(buf, ref p);
                    long csz = ReadSize(buf, ref p);
                    if (cid == ID_FILENAME) name = Str(buf, p, csz);
                    else if (cid == ID_FILEMIME) mime = Str(buf, p, csz);
                    else if (cid == ID_FILEDATA) { dataOff = baseOff + p; dataSize = csz; }
                    p += (int)csz;
                }
                bool isImage = (mime ?? "").StartsWith("image/") || (name ?? "").EndsWith(".jpg", StringComparison.OrdinalIgnoreCase)
                               || (name ?? "").EndsWith(".png", StringComparison.OrdinalIgnoreCase);
                if (dataOff >= 0 && isImage && (info.CoverOffset < 0 || (name ?? "").StartsWith("cover", StringComparison.OrdinalIgnoreCase)))
                {
                    info.CoverOffset = dataOff; info.CoverSize = dataSize; info.CoverMime = mime ?? "image/jpeg";
                }
                p = (int)Math.Min(fileEnd, int.MaxValue);
                if (p >= buf.Length) break;
            }
        }

        static void ParseInfo(byte[] b, int p, int end, MkvInfo info)
        {
            ulong scale = 1000000; double dur = 0;
            while (p < end)
            {
                uint id = ReadId(b, ref p); long sz = ReadSize(b, ref p);
                if (id == 0 || sz < 0) break;
                if (id == ID_TIMECODESCALE) scale = UInt(b, p, sz);
                else if (id == ID_DURATION)
                {
                    if (sz == 4) dur = BitConverter.Int32BitsToSingle((int)BE32(b, p));
                    else if (sz == 8) dur = BitConverter.Int64BitsToDouble((long)UInt(b, p, 8));
                }
                p += (int)sz;
            }
            info.DurationSec = dur * scale / 1e9;
        }

        static void ParseSeekHead(byte[] b, int p, int end, Dictionary<uint, long> seeks)
        {
            while (p < end)
            {
                uint id = ReadId(b, ref p); long sz = ReadSize(b, ref p); int e = (int)(p + sz);
                if (id == ID_SEEK)
                {
                    uint target = 0; long pos = -1;
                    while (p < e)
                    {
                        uint cid = ReadId(b, ref p); long csz = ReadSize(b, ref p);
                        if (cid == ID_SEEKID) target = (uint)UInt(b, p, csz);
                        else if (cid == ID_SEEKPOS) pos = (long)UInt(b, p, csz);
                        p += (int)csz;
                    }
                    if (target != 0 && pos >= 0) seeks[target] = pos;
                }
                p = e;
            }
        }

        static void ParseTracks(byte[] b, int p, int end, MkvInfo info)
        {
            while (p < end)
            {
                uint id = ReadId(b, ref p); long sz = ReadSize(b, ref p); int e = (int)Math.Min(end, p + sz);
                if (id == ID_TRACKENTRY)
                {
                    long type = -1; int vStart = -1, vEnd = -1;
                    int q = p;
                    while (q < e)
                    {
                        uint cid = ReadId(b, ref q); long csz = ReadSize(b, ref q);
                        if (cid == ID_TRACKTYPE) type = (long)UInt(b, q, csz);
                        else if (cid == ID_VIDEO) { vStart = q; vEnd = (int)(q + csz); }
                        q += (int)csz;
                    }
                    if (type == 1 && vStart >= 0 && info.Width == 0) ParseVideo(b, vStart, vEnd, info);
                }
                p = e;
            }
        }

        static void ParseVideo(byte[] b, int p, int end, MkvInfo info)
        {
            while (p < end)
            {
                uint id = ReadId(b, ref p); long sz = ReadSize(b, ref p);
                if (id == ID_PIXW) info.Width = (int)UInt(b, p, sz);
                else if (id == ID_PIXH) info.Height = (int)UInt(b, p, sz);
                else if (id == ID_STEREO) info.StereoMode = (int)UInt(b, p, sz);
                else if (id == ID_PROJECTION)
                {
                    int q = p, e = (int)(p + sz);
                    while (q < e)
                    {
                        uint cid = ReadId(b, ref q); long csz = ReadSize(b, ref q);
                        if (cid == ID_PROJTYPE) info.ProjectionType = (int)UInt(b, q, csz);
                        else if (cid == ID_PROJPRIVATE && csz >= 20)
                        {
                            // equirect: version/flags(4) then top, bottom, left, right (uint32 BE, 0.32 fixed)
                            info.BoundTop = BE32(b, q + 4); info.BoundBottom = BE32(b, q + 8);
                            info.BoundLeft = BE32(b, q + 12); info.BoundRight = BE32(b, q + 16);
                            info.HasProjectionBounds = true;
                        }
                        q += (int)csz;
                    }
                }
                p += (int)sz;
            }
        }

        // ── EBML primitives ────────────────────────────────────────────
        static uint ReadId(byte[] b, ref int p)
        {
            if (p >= b.Length) return 0;
            byte first = b[p];
            int len = first >= 0x80 ? 1 : first >= 0x40 ? 2 : first >= 0x20 ? 3 : first >= 0x10 ? 4 : 0;
            if (len == 0 || p + len > b.Length) return 0;
            uint v = 0;
            for (int i = 0; i < len; i++) v = (v << 8) | b[p + i];
            p += len;
            return v;
        }

        static long ReadSize(byte[] b, ref int p)
        {
            if (p >= b.Length) return -1;
            byte first = b[p];
            int len = 1; byte mask = 0x80;
            while (len <= 8 && (first & mask) == 0) { len++; mask >>= 1; }
            if (len > 8 || p + len > b.Length) return -1;
            long v = first & (mask - 1);
            bool allOnes = v == mask - 1;
            for (int i = 1; i < len; i++) { v = (v << 8) | b[p + i]; allOnes &= b[p + i] == 0xFF; }
            p += len;
            return allOnes ? long.MaxValue / 4 : v; // "unknown size" (live/unfinished segment)
        }

        static ulong UInt(byte[] b, int p, long sz)
        {
            ulong v = 0;
            for (int i = 0; i < sz && p + i < b.Length; i++) v = (v << 8) | b[p + i];
            return v;
        }

        static uint BE32(byte[] b, int p) => (uint)(b[p] << 24 | b[p + 1] << 16 | b[p + 2] << 8 | b[p + 3]);
        static string Str(byte[] b, int p, long sz) => System.Text.Encoding.UTF8.GetString(b, p, (int)Math.Min(sz, b.Length - p)).TrimEnd('\0');
    }
}
