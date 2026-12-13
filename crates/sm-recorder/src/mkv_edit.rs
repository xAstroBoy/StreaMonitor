//! In-place Matroska/EBML editor (port of src/utils/mkv_edit.cpp).
//!
//! Edits tags, attachments and track headers WITHOUT rewriting the
//! audio/video data, so it is instant even on 100 GB files. Same approach
//! as mkvpropedit:
//!   1. Parse the EBML structure into a position index.
//!   2. Read the target level-1 element (Tags/Tracks/Attachments) into RAM.
//!   3. Modify the sub-tree in memory and serialize it.
//!   4. If it fits the old space: overwrite + Void padding. Otherwise Void
//!      the old element and reuse a Void or append at the end of the file.
//!   5. Update the SeekHead and, when the file grew, the Segment size.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEKHEAD: u32 = 0x114D_9B74;
const ID_INFO: u32 = 0x1549_A966;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_ATTACHMENTS: u32 = 0x1941_A469;
const ID_TAGS: u32 = 0x1254_C367;
const ID_CHAPTERS: u32 = 0x1043_A770;
const ID_VOID: u32 = 0xEC;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEK_ID: u32 = 0x53AB;
const ID_SEEK_POS: u32 = 0x53AC;
const ID_TAG: u32 = 0x7373;
const ID_TARGETS: u32 = 0x63C0;
const ID_SIMPLE_TAG: u32 = 0x67C8;
const ID_TAG_NAME: u32 = 0x45A3;
const ID_TAG_STRING: u32 = 0x4487;
const ID_ATTACHED_FILE: u32 = 0x61A7;
const ID_FILE_DESC: u32 = 0x467E;
const ID_FILE_NAME: u32 = 0x466E;
const ID_FILE_MIME: u32 = 0x4660;
const ID_FILE_DATA: u32 = 0x465C;
const ID_FILE_UID: u32 = 0x46AE;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_VIDEO: u32 = 0xE0;
const ID_AUDIO: u32 = 0xE1;
const ID_STEREO_MODE: u32 = 0x53B8;
const ID_PROJECTION: u32 = 0x7670;
const ID_PROJ_TYPE: u32 = 0x7671;
const ID_PROJ_YAW: u32 = 0x7673;
const ID_PROJ_PITCH: u32 = 0x7674;
const ID_PROJ_ROLL: u32 = 0x7675;

fn is_master(id: u32) -> bool {
    matches!(
        id,
        ID_EBML | ID_SEGMENT | ID_SEEKHEAD | ID_SEEK | ID_INFO | ID_TRACKS | ID_TRACK_ENTRY | ID_VIDEO | ID_AUDIO | ID_PROJECTION
            | ID_TAGS | ID_TAG | ID_TARGETS | ID_SIMPLE_TAG | ID_ATTACHMENTS | ID_ATTACHED_FILE | ID_CLUSTER | ID_CUES
            | ID_CHAPTERS | 0x6D80 | 0x6240 | 0x5034 | 0x5035 // ContentEncodings chain
    )
}

// ── VINT helpers ────────────────────────────────────────────────────

fn vint_len(b: u8) -> usize {
    if b == 0 {
        0
    } else {
        b.leading_zeros() as usize + 1
    }
}

fn id_len(id: u32) -> usize {
    match id {
        0..=0xFF => 1,
        0x100..=0xFFFF => 2,
        0x1_0000..=0xFF_FFFF => 3,
        _ => 4,
    }
}

fn encode_id(id: u32, out: &mut Vec<u8>) {
    let n = id_len(id);
    out.extend_from_slice(&id.to_be_bytes()[4 - n..]);
}

fn vint_min_len(v: u64) -> usize {
    (1..8).find(|&n| v < (1u64 << (7 * n)) - 1).unwrap_or(8)
}

fn encode_size(v: u64, len: usize, out: &mut Vec<u8>) {
    let mut bytes = v.to_be_bytes()[8 - len..].to_vec();
    bytes[0] |= (0x100u16 >> len) as u8;
    out.extend_from_slice(&bytes);
}

/// (raw id with marker bits, encoded length)
fn read_id(buf: &[u8]) -> Option<(u32, usize)> {
    let len = vint_len(*buf.first()?);
    if len == 0 || len > 4 || buf.len() < len {
        return None;
    }
    Some((buf[..len].iter().fold(0u32, |v, b| (v << 8) | *b as u32), len))
}

/// (size or None when unknown, encoded length)
fn read_size(buf: &[u8]) -> Option<(Option<u64>, usize)> {
    let len = vint_len(*buf.first()?);
    if len == 0 || buf.len() < len {
        return None;
    }
    let mut v = (buf[0] as u64) & (0xFFu64 >> len);
    for b in &buf[1..len] {
        v = (v << 8) | *b as u64;
    }
    let unknown = (1u64 << (7 * len)) - 1;
    Some((if v == unknown { None } else { Some(v) }, len))
}

fn be_min(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        out.insert(0, (v & 0xFF) as u8);
        v >>= 8;
        if v == 0 {
            return out;
        }
    }
}

fn be_uint(d: &[u8]) -> u64 {
    d.iter().fold(0u64, |v, b| (v << 8) | *b as u64)
}

// ── In-memory tree ──────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
struct Node {
    id: u32,
    master: bool,
    data: Vec<u8>,
    children: Vec<Node>,
}

impl Node {
    fn master(id: u32, children: Vec<Node>) -> Self {
        Self { id, master: true, data: Vec::new(), children }
    }
    fn leaf(id: u32, data: Vec<u8>) -> Self {
        Self { id, master: false, data, children: Vec::new() }
    }
    fn uint(id: u32, v: u64) -> Self {
        Self::leaf(id, be_min(v))
    }
    fn float(id: u32, v: f64) -> Self {
        Self::leaf(id, v.to_be_bytes().to_vec())
    }
    fn string(id: u32, s: &str) -> Self {
        Self::leaf(id, s.as_bytes().to_vec())
    }

    fn inner(&self) -> Vec<u8> {
        if self.master {
            self.children.iter().flat_map(|c| c.serialize()).collect()
        } else {
            self.data.clone()
        }
    }

    fn serialize(&self) -> Vec<u8> {
        let inner = self.inner();
        let mut out = Vec::with_capacity(inner.len() + 12);
        encode_id(self.id, &mut out);
        encode_size(inner.len() as u64, vint_min_len(inner.len() as u64), &mut out);
        out.extend_from_slice(&inner);
        out
    }

    /// Serialize to exactly `target` bytes by widening the size field.
    fn serialize_padded(&self, target: u64) -> Option<Vec<u8>> {
        let inner = self.inner();
        let fixed = (id_len(self.id) + inner.len()) as u64;
        let size_len = target.checked_sub(fixed)? as usize;
        if !(1..=8).contains(&size_len) || vint_min_len(inner.len() as u64) > size_len {
            return None;
        }
        let mut out = Vec::with_capacity(target as usize);
        encode_id(self.id, &mut out);
        encode_size(inner.len() as u64, size_len, &mut out);
        out.extend_from_slice(&inner);
        Some(out)
    }

    fn find(&self, id: u32) -> Option<&Node> {
        self.children.iter().find(|c| c.id == id)
    }
    fn find_mut(&mut self, id: u32) -> Option<&mut Node> {
        self.children.iter_mut().find(|c| c.id == id)
    }
    /// Set (or add) a leaf child.
    fn set_leaf(&mut self, id: u32, data: &[u8]) {
        match self.find_mut(id) {
            Some(n) => n.data = data.to_vec(),
            None => self.children.push(Node::leaf(id, data.to_vec())),
        }
    }
}

fn parse_tree(parent: u32, buf: &[u8]) -> Node {
    let mut root = Node::master(parent, Vec::new());
    let mut pos = 0usize;
    while pos + 2 <= buf.len() {
        let Some((id, il)) = read_id(&buf[pos..]) else { break };
        pos += il;
        let Some((size, sl)) = read_size(&buf[pos..]) else { break };
        pos += sl;
        let Some(size) = size else { break }; // unknown size here: bail
        let size = size as usize;
        if pos + size > buf.len() {
            break; // truncated
        }
        let body = &buf[pos..pos + size];
        root.children.push(if is_master(id) { parse_tree(id, body) } else { Node::leaf(id, body.to_vec()) });
        pos += size;
    }
    root
}

// ── File level ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default)]
struct L1 {
    id: u32,
    pos: u64,
    id_len: usize,
    size_len: usize,
    /// None = unknown size
    data_size: Option<u64>,
}

impl L1 {
    fn data_pos(&self) -> u64 {
        self.pos + (self.id_len + self.size_len) as u64
    }
    fn total(&self) -> Option<u64> {
        self.data_size.map(|d| d + (self.id_len + self.size_len) as u64)
    }
}

struct Mkv {
    f: File,
    file_size: u64,
    seg_pos: u64,
    seg_id_len: usize,
    seg_size_len: usize,
    seg_data_size: Option<u64>,
    seg_data_start: u64,
    elts: Vec<L1>,
}

impl Mkv {
    fn open(path: &Path, write: bool) -> io::Result<Self> {
        let mut f = OpenOptions::new().read(true).write(write).open(path)?;
        let file_size = f.seek(SeekFrom::End(0))?;
        let mut m = Self { f, file_size, seg_pos: 0, seg_id_len: 0, seg_size_len: 0, seg_data_size: None, seg_data_start: 0, elts: Vec::new() };
        m.parse()?;
        Ok(m)
    }

    fn read_bytes(&mut self, pos: u64, count: usize) -> io::Result<Vec<u8>> {
        self.f.seek(SeekFrom::Start(pos))?;
        let mut buf = Vec::with_capacity(count.min(1 << 20));
        (&mut self.f).take(count as u64).read_to_end(&mut buf)?;
        Ok(buf)
    }

    fn header_at(&mut self, pos: u64) -> io::Result<Option<L1>> {
        let buf = self.read_bytes(pos, 12)?;
        if buf.len() < 2 {
            return Ok(None);
        }
        let Some((id, id_len)) = read_id(&buf) else { return Ok(None) };
        let Some((data_size, size_len)) = read_size(&buf[id_len..]) else { return Ok(None) };
        Ok(Some(L1 { id, pos, id_len, size_len, data_size }))
    }

    /// Scan level-1 headers from `start`. Stops at the first Cluster when
    /// `stop_at_cluster`, otherwise skips Clusters. Returns that Cluster's
    /// position.
    fn scan(&mut self, start: u64, end: u64, stop_at_cluster: bool) -> io::Result<Option<u64>> {
        let mut pos = start;
        while pos < end {
            let Some(child) = self.header_at(pos)? else {
                // a lone zero byte is padding left by an earlier edit
                if self.read_bytes(pos, 1)? == [0] {
                    pos += 1;
                    continue;
                }
                break;
            };
            if child.id == ID_CLUSTER {
                if stop_at_cluster {
                    return Ok(Some(child.pos));
                }
            } else {
                self.elts.push(child);
            }
            let Some(size) = child.data_size else { break };
            let next = child.data_pos() + size;
            if next > end {
                break;
            }
            pos = next;
        }
        Ok(None)
    }

    /// Find the Segment and index its level-1 metadata children. Uses the
    /// SeekHead to jump over the Cluster region (about 30 reads instead of
    /// thousands on a multi-GB file).
    fn parse(&mut self) -> io::Result<()> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        self.elts.clear();
        let ebml = self.header_at(0)?.filter(|h| h.id == ID_EBML).ok_or_else(|| bad("not an EBML file"))?;
        let ebml_size = ebml.data_size.ok_or_else(|| bad("EBML header of unknown size"))?;
        let seg = self.header_at(ebml.data_pos() + ebml_size)?.filter(|h| h.id == ID_SEGMENT).ok_or_else(|| bad("no Segment"))?;
        self.seg_pos = seg.pos;
        self.seg_id_len = seg.id_len;
        self.seg_size_len = seg.size_len;
        self.seg_data_size = seg.data_size;
        self.seg_data_start = seg.data_pos();
        let scan_end = match seg.data_size {
            Some(s) => self.file_size.min(self.seg_data_start + s),
            None => self.file_size,
        };

        // Phase 1: headers before the first Cluster.
        let Some(first_cluster) = self.scan(self.seg_data_start, scan_end, true)? else {
            return Ok(()); // no Clusters: everything is indexed
        };

        // Phase 2: SeekHead tells where the tail metadata starts.
        if let Some(sh) = self.find(ID_SEEKHEAD).filter(|s| s.data_size.unwrap_or(0) > 0) {
            let tree = parse_tree(ID_SEEKHEAD, &self.read_l1(&sh)?);
            let mut tail = scan_end;
            for seek in tree.children.iter().filter(|c| c.id == ID_SEEK) {
                let (Some(id), Some(pos)) = (seek.find(ID_SEEK_ID), seek.find(ID_SEEK_POS)) else { continue };
                if be_uint(&id.data) as u32 == ID_CLUSTER {
                    continue;
                }
                let abs = self.seg_data_start + be_uint(&pos.data);
                if abs > first_cluster && abs < tail {
                    tail = abs;
                }
            }
            if tail < scan_end {
                self.scan(tail, scan_end, false)?;
                return Ok(());
            }
        }

        // Fallback: walk every element.
        self.scan(first_cluster, scan_end, false)?;
        Ok(())
    }

    fn find(&self, id: u32) -> Option<L1> {
        self.elts.iter().copied().find(|e| e.id == id)
    }

    fn read_l1(&mut self, e: &L1) -> io::Result<Vec<u8>> {
        match e.data_size {
            Some(s) if s > 0 => self.read_bytes(e.data_pos(), s as usize),
            _ => Ok(Vec::new()),
        }
    }

    fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()> {
        self.f.seek(SeekFrom::Start(pos))?;
        self.f.write_all(data)
    }

    /// Fill [pos, pos+size) with an EBML Void element.
    fn write_void(&mut self, pos: u64, size: u64) -> io::Result<()> {
        if size == 0 {
            return Ok(());
        }
        if size == 1 {
            // A Void needs 2 bytes; a lone zero byte is skipped by parsers.
            return self.write_at(pos, &[0]);
        }
        for svl in 1..=8u64 {
            let Some(data) = size.checked_sub(1 + svl) else { continue };
            if vint_min_len(data) as u64 <= svl {
                let mut out = vec![0xEC];
                encode_size(data, svl as usize, &mut out);
                self.write_at(pos, &out)?;
                // zero-fill in bounded chunks (the element may be large)
                let zeros = vec![0u8; 64 * 1024];
                let mut left = data;
                while left > 0 {
                    let n = left.min(zeros.len() as u64) as usize;
                    self.f.write_all(&zeros[..n])?;
                    left -= n as u64;
                }
                return Ok(());
            }
        }
        Ok(())
    }

    /// Replace a level-1 element: in place if it fits, else in a Void,
    /// else appended. Returns the position of the new element.
    fn replace(&mut self, old: &L1, new: &[u8]) -> io::Result<u64> {
        let old_total = old.total().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "element of unknown size"))?;
        let new_total = new.len() as u64;
        if old_total >= new_total {
            self.write_at(old.pos, new)?;
            self.write_void(old.pos + new_total, old_total - new_total)?;
            self.f.flush()?;
            return Ok(old.pos);
        }
        self.write_void(old.pos, old_total)?;
        for i in 0..self.elts.len() {
            let e = self.elts[i];
            let Some(void_total) = e.total().filter(|_| e.id == ID_VOID) else { continue };
            // exact fit, or at least 2 bytes left for the remaining Void
            if void_total < new_total || (void_total != new_total && void_total < new_total + 2) {
                continue;
            }
            self.write_at(e.pos, new)?;
            self.write_void(e.pos + new_total, void_total - new_total)?;
            self.elts[i].id = 0; // consumed
            self.f.flush()?;
            return Ok(e.pos);
        }
        self.append(new)
    }

    /// Append at the end of the file and grow a finite Segment size.
    fn append(&mut self, bytes: &[u8]) -> io::Result<u64> {
        let pos = self.f.seek(SeekFrom::End(0))?;
        self.f.write_all(bytes)?;
        self.file_size = pos + bytes.len() as u64;
        if self.seg_data_size.is_some() {
            let new_size = self.file_size - self.seg_data_start;
            // Only when it fits the existing size field; otherwise the stale
            // size is left alone (players cope).
            if vint_min_len(new_size) <= self.seg_size_len {
                let mut buf = Vec::new();
                encode_size(new_size, self.seg_size_len, &mut buf);
                self.write_at(self.seg_pos + self.seg_id_len as u64, &buf)?;
                self.seg_data_size = Some(new_size);
            }
        }
        self.f.flush()?;
        Ok(pos)
    }

    /// Point the SeekHead entry of `element` at `abs_pos`, so players find
    /// a moved or appended element. Returns false when the SeekHead cannot
    /// hold the change (players then fall back to scanning).
    fn update_seek_head(&mut self, element: u32, abs_pos: u64) -> io::Result<bool> {
        let Some(sh) = self.find(ID_SEEKHEAD).filter(|s| s.data_size.unwrap_or(0) > 0) else { return Ok(false) };
        let old_total = sh.total().unwrap_or(0);
        let mut tree = parse_tree(ID_SEEKHEAD, &self.read_l1(&sh)?);
        let mut id_bytes = Vec::new();
        encode_id(element, &mut id_bytes);
        let pos_bytes = be_min(abs_pos - self.seg_data_start);

        let entry = tree.children.iter_mut().find(|s| s.id == ID_SEEK && s.find(ID_SEEK_ID).is_some_and(|n| n.data == id_bytes));
        match entry {
            Some(seek) => seek.set_leaf(ID_SEEK_POS, &pos_bytes),
            None => tree.children.push(Node::master(ID_SEEK, vec![Node::leaf(ID_SEEK_ID, id_bytes), Node::leaf(ID_SEEK_POS, pos_bytes)])),
        }

        if let Some(bytes) = tree.serialize_padded(old_total) {
            self.write_at(sh.pos, &bytes)?;
            self.f.flush()?;
            return Ok(true);
        }
        let bytes = tree.serialize();
        let new_total = bytes.len() as u64;
        if new_total <= old_total {
            self.write_at(sh.pos, &bytes)?;
            self.write_void(sh.pos + new_total, old_total - new_total)?;
            self.f.flush()?;
            return Ok(true);
        }
        // Larger: absorb a Void that directly follows the SeekHead.
        let sh_end = sh.pos + old_total;
        for i in 0..self.elts.len() {
            let e = self.elts[i];
            if e.id != ID_VOID || e.pos != sh_end {
                continue;
            }
            let combined = old_total + e.total().unwrap_or(0);
            if combined >= new_total {
                self.write_at(sh.pos, &bytes)?;
                self.write_void(sh.pos + new_total, combined - new_total)?;
                self.elts[i].id = 0;
                self.f.flush()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Write a rebuilt level-1 element and fix the SeekHead.
    fn store(&mut self, id: u32, old: Option<L1>, node: &Node) -> io::Result<()> {
        let bytes = node.serialize();
        let pos = match old {
            Some(o) => self.replace(&o, &bytes)?,
            None => self.append(&bytes)?,
        };
        self.update_seek_head(id, pos)?;
        self.f.sync_data().ok();
        Ok(())
    }

    fn load(&mut self, id: u32) -> io::Result<(Option<L1>, Node)> {
        let old = self.find(id);
        let node = match &old {
            Some(o) => parse_tree(id, &self.read_l1(o)?),
            None => Node::master(id, Vec::new()),
        };
        Ok((old, node))
    }
}

fn random_uid() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish() | 1
}

// ── Public API ──────────────────────────────────────────────────────

/// True when the file starts with the EBML magic (a real Matroska file,
/// whatever its extension says).
pub fn is_matroska(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && magic == [0x1A, 0x45, 0xDF, 0xA3]
}

/// Read a global tag value.
pub fn read_tag(path: &Path, key: &str) -> io::Result<Option<String>> {
    let mut mkv = Mkv::open(path, false)?;
    let (_, tags) = mkv.load(ID_TAGS)?;
    for tag in tags.children.iter().filter(|t| t.id == ID_TAG) {
        for st in tag.children.iter().filter(|s| s.id == ID_SIMPLE_TAG) {
            if st.find(ID_TAG_NAME).is_some_and(|n| n.data == key.as_bytes()) {
                return Ok(Some(st.find(ID_TAG_STRING).map(|v| String::from_utf8_lossy(&v.data).into_owned()).unwrap_or_default()));
            }
        }
    }
    Ok(None)
}

/// Add or update a global tag (key=value), keeping every other tag.
pub fn write_tag(path: &Path, key: &str, value: &str) -> io::Result<()> {
    let mut mkv = Mkv::open(path, true)?;
    let (old, mut tags) = mkv.load(ID_TAGS)?;
    let existing = tags
        .children
        .iter_mut()
        .filter(|t| t.id == ID_TAG)
        .flat_map(|t| t.children.iter_mut())
        .find(|st| st.id == ID_SIMPLE_TAG && st.find(ID_TAG_NAME).is_some_and(|n| n.data == key.as_bytes()));
    match existing {
        Some(st) => st.set_leaf(ID_TAG_STRING, value.as_bytes()),
        None => {
            let simple = Node::master(ID_SIMPLE_TAG, vec![Node::string(ID_TAG_NAME, key), Node::string(ID_TAG_STRING, value)]);
            // empty Targets = global scope
            tags.children.push(Node::master(ID_TAG, vec![Node::master(ID_TARGETS, Vec::new()), simple]));
        }
    }
    mkv.store(ID_TAGS, old, &tags)
}

/// Add or replace the cover art (attachment "cover.jpg"). Other
/// non-image attachments are kept.
pub fn set_cover_art(path: &Path, jpeg: &[u8]) -> io::Result<()> {
    if jpeg.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty cover image"));
    }
    let mut mkv = Mkv::open(path, true)?;
    let (old, mut att) = mkv.load(ID_ATTACHMENTS)?;
    att.children.retain(|af| af.id != ID_ATTACHED_FILE || !af.find(ID_FILE_MIME).is_some_and(|m| m.data.starts_with(b"image/")));
    att.children.push(Node::master(
        ID_ATTACHED_FILE,
        vec![
            Node::string(ID_FILE_NAME, "cover.jpg"),
            Node::string(ID_FILE_DESC, "cover"),
            Node::string(ID_FILE_MIME, "image/jpeg"),
            Node::leaf(ID_FILE_DATA, jpeg.to_vec()),
            Node::uint(ID_FILE_UID, random_uid()),
        ],
    ));
    mkv.store(ID_ATTACHMENTS, old, &att)
}

/// Copy the Attachments (cover art) and Tags of `src` into `dst`,
/// replacing what `dst` has of them. Both must be Matroska files.
pub fn copy_attachments_and_tags(src: &Path, dst: &Path) -> io::Result<()> {
    let mut s = Mkv::open(src, false)?;
    let mut d = Mkv::open(dst, true)?;
    for id in [ID_ATTACHMENTS, ID_TAGS] {
        let (found, node) = s.load(id)?;
        if found.is_none() || node.children.is_empty() {
            continue;
        }
        let (old, _) = d.load(id)?;
        d.store(id, old, &node)?;
    }
    Ok(())
}

/// True when the file carries an image attachment.
pub fn has_cover_art(path: &Path) -> io::Result<bool> {
    let mut mkv = Mkv::open(path, false)?;
    let (_, att) = mkv.load(ID_ATTACHMENTS)?;
    Ok(att.children.iter().any(|af| af.id == ID_ATTACHED_FILE && af.find(ID_FILE_MIME).is_some_and(|m| m.data.starts_with(b"image/"))))
}

/// Rename the first image attachment to "cover.jpg" / description "cover"
/// (what DLNA players look for). Returns false when there is none.
pub fn fix_cover_meta(path: &Path) -> io::Result<bool> {
    let mut mkv = Mkv::open(path, true)?;
    let (Some(old), mut att) = mkv.load(ID_ATTACHMENTS)? else { return Ok(false) };
    let Some(af) = att.children.iter_mut().find(|af| af.id == ID_ATTACHED_FILE && af.find(ID_FILE_MIME).is_some_and(|m| m.data.starts_with(b"image/"))) else {
        return Ok(false);
    };
    af.set_leaf(ID_FILE_NAME, b"cover.jpg");
    af.set_leaf(ID_FILE_DESC, b"cover");
    mkv.store(ID_ATTACHMENTS, Some(old), &att)?;
    Ok(true)
}

/// Set VR 180 side-by-side metadata on the first video track:
/// StereoMode=1 (left eye first) and Projection { equirectangular, 0/0/0 }.
/// Returns false when the file has no video track.
pub fn set_vr180_sbs(path: &Path) -> io::Result<bool> {
    let mut mkv = Mkv::open(path, true)?;
    let (Some(old), mut tracks) = mkv.load(ID_TRACKS)? else { return Ok(false) };
    let Some(entry) = tracks.children.iter_mut().find(|te| te.id == ID_TRACK_ENTRY && te.find(ID_TRACK_TYPE).is_some_and(|t| be_uint(&t.data) == 1)) else {
        return Ok(false);
    };
    if entry.find(ID_VIDEO).is_none() {
        entry.children.push(Node::master(ID_VIDEO, Vec::new()));
    }
    let video = entry.find_mut(ID_VIDEO).expect("video element exists");
    video.children.retain(|c| c.id != ID_STEREO_MODE && c.id != ID_PROJECTION);
    video.children.push(Node::uint(ID_STEREO_MODE, 1));
    video.children.push(Node::master(
        ID_PROJECTION,
        vec![Node::uint(ID_PROJ_TYPE, 1), Node::float(ID_PROJ_YAW, 0.0), Node::float(ID_PROJ_PITCH, 0.0), Node::float(ID_PROJ_ROLL, 0.0)],
    ));
    mkv.store(ID_TRACKS, Some(old), &tracks)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elem(id: u32, body: &[u8]) -> Vec<u8> {
        Node::leaf(id, body.to_vec()).serialize()
    }

    /// EBML header + Segment{SeekHead, Void, Info, Tracks(video), Cluster}.
    /// `finite`: Segment with a known size (8-byte field) or unknown size.
    fn sample(finite: bool, void: usize) -> Vec<u8> {
        let track = Node::master(ID_TRACK_ENTRY, vec![Node::uint(0xD7, 1), Node::uint(ID_TRACK_TYPE, 1), Node::master(ID_VIDEO, vec![Node::uint(0xB0, 640)])]);
        let tracks = Node::master(ID_TRACKS, vec![track]).serialize();
        let info = elem(ID_INFO, &elem(0x2AD7B1, &[0x0F, 0x42, 0x40]));
        let cluster = elem(ID_CLUSTER, &[0xE7, 0x81, 0x00, 0xA3, 0x84, 0x81, 0, 0, 0]);
        let seek = |id: u32, pos: u64| {
            let mut idb = Vec::new();
            encode_id(id, &mut idb);
            Node::master(ID_SEEK, vec![Node::leaf(ID_SEEK_ID, idb), Node::leaf(ID_SEEK_POS, be_min(pos))])
        };
        // SeekHead size does not depend on the (1-byte) positions
        let sh_len = Node::master(ID_SEEKHEAD, vec![seek(ID_INFO, 1), seek(ID_TRACKS, 1)]).serialize().len();
        let void_el = if void >= 3 {
            let mut v = vec![0xEC];
            encode_size(void as u64 - 3, 2, &mut v);
            v.resize(void, 0);
            v
        } else {
            Vec::new()
        };
        let info_pos = (sh_len + void_el.len()) as u64;
        let sh = Node::master(ID_SEEKHEAD, vec![seek(ID_INFO, info_pos), seek(ID_TRACKS, info_pos + info.len() as u64)]).serialize();
        assert_eq!(sh.len(), sh_len);
        let body = [sh, void_el, info, tracks, cluster].concat();
        let mut out = elem(ID_EBML, &elem(0x4282, b"matroska"));
        encode_id(ID_SEGMENT, &mut out);
        if finite {
            encode_size(body.len() as u64, 8, &mut out);
        } else {
            out.push(0xFF);
        }
        out.extend_from_slice(&body);
        out
    }

    fn write_sample(dir: &tempfile::TempDir, name: &str, finite: bool, void: usize) -> std::path::PathBuf {
        let p = dir.path().join(name);
        std::fs::write(&p, sample(finite, void)).unwrap();
        p
    }

    /// Every level-1 element must parse back with a full sequential walk
    /// (no SeekHead shortcut) and exactly fill the file.
    fn walk(path: &Path) -> Vec<u32> {
        let data = std::fs::read(path).unwrap();
        let (_, il) = read_id(&data).unwrap();
        let (sz, sl) = read_size(&data[il..]).unwrap();
        let mut pos = il + sl + sz.unwrap() as usize;
        let (seg, il) = read_id(&data[pos..]).unwrap();
        assert_eq!(seg, ID_SEGMENT);
        let (seg_size, sl) = read_size(&data[pos + il..]).unwrap();
        pos += il + sl;
        if let Some(s) = seg_size {
            assert_eq!(pos + s as usize, data.len(), "segment size must cover the file");
        }
        let mut ids = Vec::new();
        while pos < data.len() {
            if data[pos] == 0 {
                pos += 1; // single padding byte
                continue;
            }
            let (id, il) = read_id(&data[pos..]).expect("valid id");
            let (sz, sl) = read_size(&data[pos + il..]).expect("valid size");
            ids.push(id);
            pos += il + sl + sz.expect("known size") as usize;
        }
        assert_eq!(pos, data.len());
        ids
    }

    #[test]
    fn vint_roundtrip() {
        for v in [0u64, 1, 126, 127, 128, 16382, 16383, 16384, 0x1F_FFFE, 0x1F_FFFF, 1 << 40] {
            let mut b = Vec::new();
            encode_size(v, vint_min_len(v), &mut b);
            assert_eq!(read_size(&b), Some((Some(v), b.len())), "{v}");
        }
        assert_eq!(read_size(&[0xFF]), Some((None, 1)));
        assert_eq!(read_id(&[0x1A, 0x45, 0xDF, 0xA3]), Some((ID_EBML, 4)));
        assert_eq!(vint_min_len(126), 1);
        assert_eq!(vint_min_len(127), 2);
    }

    #[test]
    fn tag_roundtrip_appends_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        for finite in [true, false] {
            let p = write_sample(&dir, &format!("t{finite}.mkv"), finite, 40);
            assert!(is_matroska(&p));
            assert_eq!(read_tag(&p, "THUMBNAILED").unwrap(), None);
            write_tag(&p, "THUMBNAILED", "done").unwrap();
            assert_eq!(read_tag(&p, "THUMBNAILED").unwrap().as_deref(), Some("done"));
            write_tag(&p, "OTHER", "x").unwrap();
            write_tag(&p, "THUMBNAILED", "a much longer value than before").unwrap();
            assert_eq!(read_tag(&p, "THUMBNAILED").unwrap().as_deref(), Some("a much longer value than before"));
            assert_eq!(read_tag(&p, "OTHER").unwrap().as_deref(), Some("x"));
            let ids = walk(&p);
            assert_eq!(ids.iter().filter(|i| **i == ID_TAGS).count(), 1);
            assert!(ids.contains(&ID_CLUSTER) && ids.contains(&ID_TRACKS));
            // the SeekHead now lists Tags (found through the tail jump)
            let mut m = Mkv::open(&p, false).unwrap();
            let sh = m.find(ID_SEEKHEAD).unwrap();
            let tree = parse_tree(ID_SEEKHEAD, &m.read_l1(&sh).unwrap());
            let tags_pos = m.find(ID_TAGS).unwrap().pos - m.seg_data_start;
            assert!(tree.children.iter().any(|s| s.find(ID_SEEK_ID).is_some_and(|n| be_uint(&n.data) as u32 == ID_TAGS) && s.find(ID_SEEK_POS).is_some_and(|n| be_uint(&n.data) == tags_pos)));
        }
    }

    #[test]
    fn cover_art_set_replace_and_fix() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_sample(&dir, "c.mkv", true, 0);
        assert!(!has_cover_art(&p).unwrap());
        assert!(!fix_cover_meta(&p).unwrap());
        set_cover_art(&p, &[0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9]).unwrap();
        set_cover_art(&p, &vec![7u8; 5000]).unwrap();
        assert!(has_cover_art(&p).unwrap());
        assert!(fix_cover_meta(&p).unwrap());
        let mut m = Mkv::open(&p, false).unwrap();
        let (_, att) = m.load(ID_ATTACHMENTS).unwrap();
        assert_eq!(att.children.len(), 1, "old cover replaced");
        assert_eq!(att.children[0].find(ID_FILE_DATA).unwrap().data, vec![7u8; 5000]);
        walk(&p);
    }

    #[test]
    fn vr_metadata_grows_tracks_in_front_of_clusters() {
        let dir = tempfile::tempdir().unwrap();
        for void in [0usize, 200] {
            let p = write_sample(&dir, &format!("v{void}.mkv"), true, void);
            assert!(set_vr180_sbs(&p).unwrap());
            assert!(set_vr180_sbs(&p).unwrap(), "idempotent");
            let mut m = Mkv::open(&p, false).unwrap();
            let (_, tracks) = m.load(ID_TRACKS).unwrap();
            let video = tracks.children[0].find(ID_VIDEO).unwrap();
            assert_eq!(video.find(0xB0).map(|n| be_uint(&n.data)), Some(640), "existing fields kept");
            assert_eq!(video.find(ID_STEREO_MODE).map(|n| be_uint(&n.data)), Some(1));
            assert_eq!(video.children.iter().filter(|c| c.id == ID_PROJECTION).count(), 1);
            let ids = walk(&p);
            assert_eq!(ids.iter().filter(|i| **i == ID_TRACKS).count(), 1);
            if void == 200 {
                // the bigger Tracks element went into the reserved Void, before the Cluster
                let t = ids.iter().position(|i| *i == ID_TRACKS).unwrap();
                let c = ids.iter().position(|i| *i == ID_CLUSTER).unwrap();
                assert!(t < c);
            }
        }
    }

    #[test]
    fn rejects_non_matroska() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.mkv");
        std::fs::write(&p, b"\0\0\0\x18ftypisom not matroska").unwrap();
        assert!(!is_matroska(&p));
        assert!(write_tag(&p, "A", "b").is_err());
    }
}
