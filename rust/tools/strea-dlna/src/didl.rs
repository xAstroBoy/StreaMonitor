//! Pure text generation: XML escaping, device/service descriptions, SOAP
//! envelopes, DIDL-Lite items and the admin page (ported from Program.cs).

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};

use crate::mkv_meta::MkvInfo;

// ── string helpers ───────────────────────────────────────────────────────────

/// `SecurityElement.Escape`: escapes `< > " ' &`.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            '&' => o.push_str("&amp;"),
            c => o.push(c),
        }
    }
    o
}

/// Minimal `WebUtility.HtmlDecode`: the XML entities plus numeric references.
pub fn html_decode(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut o = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = rest.find('&') {
        o.push_str(&rest[..a]);
        rest = &rest[a..];
        let Some(semi) = rest.find(';').filter(|&i| i <= 10) else {
            o.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let rep = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                if let Some(h) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                    u32::from_str_radix(h, 16).ok().and_then(char::from_u32)
                } else if let Some(d) = ent.strip_prefix('#') {
                    d.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    None
                }
            }
        };
        match rep {
            Some(c) => {
                o.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                o.push('&');
                rest = &rest[1..];
            }
        }
    }
    o.push_str(rest);
    o
}

/// `Uri.EscapeDataString`: percent-encode everything but RFC 3986 unreserved characters.
pub fn escape_data_string(s: &str) -> String {
    let mut o = String::with_capacity(s.len() * 3);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn last_sep(path: &str) -> Option<usize> {
    path.rfind(['\\', '/'])
}

/// `Path.GetFileName`.
pub fn file_name(path: &str) -> &str {
    match last_sep(path) {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// `Path.GetExtension` (with the dot, "" when none).
pub fn extension(path: &str) -> &str {
    let name = file_name(path);
    match name.rfind('.') {
        Some(i) if i + 1 < name.len() => &name[i..],
        _ => "",
    }
}

/// `Path.GetFileNameWithoutExtension`.
pub fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    match name.rfind('.') {
        Some(i) => &name[..i],
        None => name,
    }
}

/// `Path.GetDirectoryName`: `None` for a root ("F:\", "/") or a bare name.
pub fn dir_name(path: &str) -> Option<&str> {
    let trimmed_root = |p: &str| p.len() == 3 && p.as_bytes()[1] == b':' && matches!(p.as_bytes()[2], b'\\' | b'/');
    if path.is_empty() || trimmed_root(path) || path == "/" || path == "\\" {
        return None;
    }
    let i = last_sep(path)?;
    if i == 0 {
        return Some(&path[..1]);
    }
    // "F:\x" -> "F:\"
    if i == 2 && path.as_bytes()[1] == b':' {
        return Some(&path[..3]);
    }
    Some(&path[..i])
}

/// Title of a folder: the last path component.
pub fn folder_title(path: &str) -> &str {
    file_name(path.trim_end_matches(['\\', '/']))
}

pub fn content_type(path: &str) -> &'static str {
    match extension(path).to_ascii_lowercase().as_str() {
        ".mkv" => "video/x-matroska",
        ".mp4" | ".m4v" => "video/mp4",
        ".webm" => "video/webm",
        ".mov" => "video/quicktime",
        ".avi" => "video/x-msvideo",
        ".ts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

pub fn dlna_duration(sec: f64) -> String {
    if sec <= 0.0 || sec.is_nan() {
        return "0:00:00".into();
    }
    let t = sec as u64;
    format!("{}:{:02}:{:02}", t / 3600, (t / 60) % 60, t % 60)
}

pub fn month_from_name(s: &str) -> u32 {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return 0;
    }
    const FULL: [&str; 12] =
        ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
    for (i, m) in FULL.iter().enumerate() {
        if s == *m || s == m[..3] {
            return i as u32 + 1;
        }
    }
    0
}

/// The recording's date: parsed from the StreaMonitor folder layout
/// (`<model>/<year>/<Month>/<day>.mkv`) when present, else the file's timestamp.
/// The time of day always comes from `mtime` (local).
pub fn recording_date(path: &str, mtime: NaiveDateTime) -> NaiveDateTime {
    let parts: Vec<&str> = path.split(['\\', '/']).collect();
    let mut year = 0i32;
    let mut yi = 0usize;
    for (i, p) in parts.iter().enumerate() {
        if p.len() == 4 {
            if let Ok(y) = p.trim().parse::<i32>() {
                if (1990..=2100).contains(&y) {
                    year = y;
                    yi = i;
                }
            }
        }
    }
    if year > 0 {
        let month = parts[yi + 1..].iter().map(|p| month_from_name(p)).find(|m| *m > 0).unwrap_or(0);
        if month > 0 {
            let stem = file_stem(path);
            let digits: String = stem.chars().take(2).take_while(|c| c.is_ascii_digit()).collect();
            let mut day = match digits.parse::<u32>() {
                Ok(d) if (1..=31).contains(&d) => d,
                _ => 1,
            };
            let dim = days_in_month(year, month);
            day = day.min(dim);
            if let Some(d) = NaiveDate::from_ymd_opt(year, month, day).and_then(|d| d.and_hms_opt(mtime.hour(), mtime.minute(), mtime.second())) {
                return d;
            }
        }
    }
    mtime
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(ny, nm, 1).and_then(|d| d.pred_opt()).map(|d| d.day()).unwrap_or(28)
}

// ── VR labels ────────────────────────────────────────────────────────────────

fn is_180(m: &MkvInfo, side_by_side: bool, top_bottom: bool) -> bool {
    if m.has_projection_bounds {
        return m.bound_left as u64 + m.bound_right as u64 >= 0x6000_0000;
    }
    let (mut w, mut h) = (m.width as f64, m.height as f64);
    if side_by_side {
        w /= 2.0;
    } else if top_bottom {
        h /= 2.0;
    }
    h > 0.0 && w / h < 1.5
}

/// Human-readable VR tag from Matroska stereo/projection, or "" for flat 2D.
/// (Unused by the server, like in the original: titles stay clean.)
#[allow(dead_code)]
pub fn vr_label(m: &MkvInfo) -> String {
    let layout = match m.stereo_mode {
        1 | 11 => "SBS",
        2 | 3 => "TB",
        _ => "",
    };
    if layout.is_empty() && m.projection_type < 0 {
        return String::new();
    }
    if m.projection_type == 1 {
        let head = if is_180(m, layout == "SBS", layout == "TB") { "180° Fisheye" } else { "360°" };
        return if layout.is_empty() { head.to_string() } else { format!("{head} {layout}") };
    }
    layout.to_string() // flat SBS/TB (3D screen)
}

/// SKYBOX filename keyword for a VR file. SKYBOX matches these (case-insensitive)
/// in the file/folder name and PRIORITIZES them over its own detection, so this
/// overrides the equirectangular tag that these fisheye recordings carry and makes
/// SKYBOX project them as 180 fisheye (otherwise they play warped). Appended to the
/// advertised stream filename only (does not affect how the media id resolves).
pub fn skybox_vr_tag(m: &MkvInfo) -> String {
    if m.projection_type != 1 {
        return String::new(); // only spherical/VR content
    }
    let lt = match m.stereo_mode {
        1 | 11 => "LR",
        2 | 3 => "TB",
        _ => "2D",
    };
    if is_180(m, lt == "LR", lt == "TB") {
        format!("{lt}_180_FISHEYE")
    } else {
        format!("{lt}_360")
    }
}

// ── SOAP ─────────────────────────────────────────────────────────────────────

/// Tolerant argument extraction: handles namespaced/un-namespaced element names.
pub fn xml_arg(xml: &str, tag: &str) -> Option<String> {
    let i = match xml.find(&format!("<{tag}")) {
        Some(i) => i,
        None => {
            let c = xml.find(&format!(":{tag}"))?;
            xml[..=c].rfind('<')?
        }
    };
    let gt = i + xml[i..].find('>')?;
    let close = gt + xml[gt..].find("</")?;
    Some(html_decode(xml[gt + 1..close].trim()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct BrowseRequest {
    pub object_id: String,
    /// "BrowseMetadata" or "BrowseDirectChildren"
    pub flag: String,
    pub start: usize,
    pub count: usize,
}

pub fn parse_browse(body: &str) -> BrowseRequest {
    let start = xml_arg(body, "StartingIndex").and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    let req = xml_arg(body, "RequestedCount").and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    BrowseRequest {
        object_id: xml_arg(body, "ObjectID").unwrap_or_else(|| "0".into()),
        flag: xml_arg(body, "BrowseFlag").unwrap_or_else(|| "BrowseDirectChildren".into()),
        start: start.max(0) as usize,
        count: if req <= 0 { usize::MAX } else { req as usize },
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CdAction {
    Browse,
    GetSearchCapabilities,
    GetSortCapabilities,
    GetSystemUpdateId,
    Unknown,
}

/// Which ContentDirectory action a request is. Browse wins whenever the header
/// or body mentions it (same tolerant rule as the original).
pub fn cd_action(soap_action: &str, body: &str) -> CdAction {
    let has = |n: &str| soap_action.contains(n) || body.contains(n);
    if has("Browse") {
        CdAction::Browse
    } else if has("GetSearchCapabilities") {
        CdAction::GetSearchCapabilities
    } else if has("GetSortCapabilities") {
        CdAction::GetSortCapabilities
    } else if has("GetSystemUpdateID") {
        CdAction::GetSystemUpdateId
    } else {
        CdAction::Unknown
    }
}

pub const DIDL_OPEN: &str = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/">"#;
pub const DIDL_CLOSE: &str = "</DIDL-Lite>";
/// Title prefix of a recording that is still being written.
pub const LIVE_MARK: &str = "● LIVE ";

pub fn browse_response(didl: &str, returned: usize, total: usize, update_id: u32) -> String {
    format!(
        r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
 <s:Body>
  <u:BrowseResponse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">
   <Result>{}</Result>
   <NumberReturned>{returned}</NumberReturned>
   <TotalMatches>{total}</TotalMatches>
   <UpdateID>{update_id}</UpdateID>
  </u:BrowseResponse>
 </s:Body>
</s:Envelope>"#,
        esc(didl)
    )
}

/// `<u:{action}Response>` with a single out argument (the small CD getters).
pub fn simple_cd_response(action: &str, arg: &str, value: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
 <s:Body><u:{action}Response xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><{arg}>{}</{arg}></u:{action}Response></s:Body>
</s:Envelope>"#,
        esc(value)
    )
}

pub const PROTOCOL_INFO_RESPONSE: &str = r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
 <s:Body><u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
  <Source>http-get:*:video/x-matroska:*,http-get:*:video/mp4:*,http-get:*:video/webm:*,http-get:*:image/jpeg:*</Source>
  <Sink></Sink>
 </u:GetProtocolInfoResponse></s:Body>
</s:Envelope>"#;

pub fn soap_fault(code: i32, msg: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault>
<faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>
<detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode><errorDescription>{msg}</errorDescription></UPnPError></detail>
</s:Fault></s:Body></s:Envelope>"#
    )
}

// ── DIDL-Lite ────────────────────────────────────────────────────────────────

pub fn container_xml(id: &str, parent_id: &str, title: &str) -> String {
    format!(
        r#"<container id="{}" parentID="{}" restricted="1" searchable="0"><dc:title>{}</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#,
        esc(id),
        esc(parent_id),
        esc(title)
    )
}

/// Everything `<item>` needs, gathered from the filesystem by the caller.
#[derive(Debug, Clone)]
pub struct VideoItem<'a> {
    /// Versioned id (path + mtime + size): a re-recorded file at the same path gets
    /// a new id and new thumb/media URLs, so SKYBOX can't show a stale thumbnail.
    pub id: &'a str,
    pub parent_id: &'a str,
    pub path: &'a str,
    pub base_url: &'a str,
    pub info: &'a MkvInfo,
    /// still being recorded
    pub live: bool,
    /// size so far (snapshot for live files); 0 = unknown
    pub size: u64,
    /// duration to advertise (for live: time since the recording started)
    pub duration_sec: f64,
    pub date: NaiveDateTime,
}

pub fn video_item_xml(v: &VideoItem) -> String {
    let mut didl = String::with_capacity(1024);
    // Clean title: the real name only. No appended format labels.
    // A recording in progress is marked so it stands out in the player's list.
    let stem = file_stem(v.path);
    let title = if v.live { format!("{LIVE_MARK}{stem}") } else { stem.to_string() };
    let res = if v.info.width > 0 && v.info.height > 0 { format!(r#" resolution="{}x{}""#, v.info.width, v.info.height) } else { String::new() };
    let dur = if v.duration_sec > 0.0 { format!(r#" duration="{}""#, dlna_duration(v.duration_sec)) } else { String::new() };
    let size = if v.size > 0 { format!(r#" size="{}""#, v.size) } else { String::new() };

    didl.push_str(&format!(r#"<item id="{}" parentID="{}" restricted="1">"#, esc(v.id), esc(v.parent_id)));
    didl.push_str(&format!("<dc:title>{}</dc:title>", esc(&title)));
    didl.push_str("<upnp:class>object.item.videoItem</upnp:class>");
    // The recording's own date (so SKYBOX shows a real date, not blank/grey).
    didl.push_str(&format!("<dc:date>{}</dc:date>", v.date.format("%Y-%m-%dT%H:%M:%S")));
    // Always advertise a thumbnail URL; /thumb resolves it lazily (embedded cover,
    // sidecar, movie poster, or an ffmpeg frame).
    // ?r= bumps when poster logic changes, so SKYBOX drops thumbnails it cached from older (wrong) lookups.
    let thumb = esc(&format!("{}/thumb/{}?r=2", v.base_url, v.id));
    didl.push_str(&format!(r#"<upnp:albumArtURI dlna:profileID="JPEG_TN">{thumb}</upnp:albumArtURI>"#));
    didl.push_str(&format!("<upnp:icon>{thumb}</upnp:icon>"));
    let protocol_info =
        format!("http-get:*:{}:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000", content_type(v.path));
    // The advertised stream filename carries the SKYBOX VR keyword (e.g. LR_180_FISHEYE)
    // so SKYBOX projects VR files correctly. SKYBOX reads this from the URL but shows
    // dc:title to the user, so the keyword never appears as the on-screen name.
    let vr_tag = skybox_vr_tag(v.info);
    let display_name = if vr_tag.is_empty() { file_name(v.path).to_string() } else { format!("{}_{}{}", file_stem(v.path), vr_tag, extension(v.path)) };
    let fname = escape_data_string(&display_name);
    // ?live=1 tells the headset mod this recording is still growing (auto-resync near the end).
    let url = format!("{}/media/{}/{}{}", v.base_url, v.id, fname, if v.live { "?live=1" } else { "" });
    didl.push_str(&format!(r#"<res protocolInfo="{protocol_info}"{size}{dur}{res}>{}</res>"#, esc(&url)));
    didl.push_str("</item>");
    didl
}

// ── device / service descriptions ────────────────────────────────────────────

pub fn description_xml(name: &str, uuid: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-dlna-org:device-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>
    <friendlyName>{}</friendlyName>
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
</root>"#,
        esc(name)
    )
}

pub const CONTENT_DIRECTORY_SCPD: &str = r#"<?xml version="1.0"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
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
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_ObjectID</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Result</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_BrowseFlag</name><dataType>string</dataType><allowedValueList><allowedValue>BrowseMetadata</allowedValue><allowedValue>BrowseDirectChildren</allowedValue></allowedValueList></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Filter</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_SortCriteria</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Index</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Count</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_UpdateID</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>SearchCapabilities</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>SortCapabilities</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="yes"><name>SystemUpdateID</name><dataType>ui4</dataType></stateVariable>
 </serviceStateTable>
</scpd>"#;

pub const CONNECTION_MANAGER_SCPD: &str = r#"<?xml version="1.0"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <actionList>
  <action><name>GetProtocolInfo</name><argumentList>
   <argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
   <argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
  </argumentList></action>
 </actionList>
 <serviceStateTable>
  <stateVariable sendEvents="yes"><name>SourceProtocolInfo</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="yes"><name>SinkProtocolInfo</name><dataType>string</dataType></stateVariable>
 </serviceStateTable>
</scpd>"#;

// ── admin page ───────────────────────────────────────────────────────────────

const ADMIN_STYLE: &str = r#"<style>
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
</style></head><body><div class="wrap">"#;

/// Self-contained folder-management page. Lists each shared root (path, exists)
/// with a remove button, plus a box to add a new folder by path. No external assets.
pub fn admin_page(roots: &[(String, bool)], name: &str, ip: &str, port: u16, err: &str) -> String {
    let mut sb = String::with_capacity(4096);
    sb.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">");
    sb.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    sb.push_str(&format!("<title>{} · StreaDLNA</title>", esc(name)));
    sb.push_str(ADMIN_STYLE);
    sb.push_str(&format!("<h1>📁 {}</h1>", esc(name)));
    sb.push_str(&format!(
        "<p class=\"sub\">DLNA server on <code>{ip}:{port}</code> — shows up in SKYBOX → Network. Add or remove the folders it shares below.</p>"
    ));
    if !err.is_empty() {
        sb.push_str(&format!("<div class=\"err\">⚠ {}</div>", esc(err)));
    }

    sb.push_str("<label class=\"lbl\">Shared folders</label><div class=\"card\">");
    if roots.is_empty() {
        sb.push_str("<div class=\"empty\">No folders yet. Add one below.</div>");
    }
    for (r, exists) in roots {
        sb.push_str("<div class=\"row\">");
        sb.push_str(&format!("<div class=\"path\">{}</div>", esc(r)));
        if !exists {
            sb.push_str("<span class=\"badge gone\">missing</span>");
        }
        sb.push_str("<form method=\"post\" action=\"/admin/remove\" style=\"margin:0\">");
        sb.push_str(&format!("<input type=\"hidden\" name=\"path\" value=\"{}\">", esc(r)));
        sb.push_str("<button class=\"rm\" title=\"Remove\">🗑 Remove</button></form>");
        sb.push_str("</div>");
    }
    sb.push_str("</div>");

    sb.push_str("<label class=\"lbl\">Add a folder</label>");
    sb.push_str("<form class=\"add\" method=\"post\" action=\"/admin/add\">");
    sb.push_str("<input type=\"text\" name=\"path\" placeholder=\"e.g.  F:\\StripChat VR\" autocomplete=\"off\" autofocus>");
    sb.push_str("<button>Add</button></form>");
    sb.push_str("<p class=\"hint\">Paste a full folder path from this PC. Symlinks and junctions are followed.</p>");

    sb.push_str("</div></body></html>");
    sb
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, s).unwrap()
    }

    #[test]
    fn escaping() {
        assert_eq!(esc(r#"a<b>&"c'"#), "a&lt;b&gt;&amp;&quot;c&apos;");
        assert_eq!(html_decode("a&lt;b&gt;&amp;&quot;&apos;&#65;&#x42; & x &bogus; y"), "a<b>&\"'AB & x &bogus; y");
        assert_eq!(escape_data_string("a b_LR.mkv"), "a%20b_LR.mkv");
        assert_eq!(escape_data_string("é(1)&?"), "%C3%A9%281%29%26%3F");
    }

    #[test]
    fn path_helpers() {
        assert_eq!(file_name(r"F:\a\b.c.mkv"), "b.c.mkv");
        assert_eq!(file_stem(r"F:\a\b.c.mkv"), "b.c");
        assert_eq!(extension(r"F:\a\b.c.MKV"), ".MKV");
        assert_eq!(extension(r"F:\a.b\noext"), "");
        assert_eq!(dir_name(r"F:\a\b.mkv"), Some(r"F:\a"));
        assert_eq!(dir_name(r"F:\a"), Some("F:\\"));
        assert_eq!(dir_name("F:\\"), None);
        assert_eq!(dir_name("/x"), Some("/"));
        assert_eq!(folder_title("F:\\StripChat VR\\"), "StripChat VR");
        assert_eq!(content_type("x.MKV"), "video/x-matroska");
        assert_eq!(content_type("x.m4v"), "video/mp4");
        assert_eq!(content_type("x.ts"), "video/mp2t");
        assert_eq!(content_type("x.bin"), "application/octet-stream");
    }

    #[test]
    fn durations_and_months() {
        assert_eq!(dlna_duration(0.0), "0:00:00");
        assert_eq!(dlna_duration(f64::NAN), "0:00:00");
        assert_eq!(dlna_duration(59.9), "0:00:59");
        assert_eq!(dlna_duration(3725.2), "1:02:05");
        assert_eq!(dlna_duration(100.0 * 3600.0 + 1.0), "100:00:01");
        assert_eq!(month_from_name(" March "), 3);
        assert_eq!(month_from_name("dec"), 12);
        assert_eq!(month_from_name("may"), 5);
        assert_eq!(month_from_name("VR"), 0);
    }

    #[test]
    fn recording_date_from_layout() {
        let m = dt(2026, 12, 1, 21, 30, 5);
        assert_eq!(recording_date(r"F:\StripChat\model\2024\February\31_part2.mkv", m), dt(2024, 2, 29, 21, 30, 5));
        assert_eq!(recording_date(r"F:\StripChat\model\2025\March\VR\7.mkv", m), dt(2025, 3, 7, 21, 30, 5));
        assert_eq!(recording_date(r"F:\StripChat\model\2025\Mar\clip.mkv", m), dt(2025, 3, 1, 21, 30, 5));
        // no month folder / no year -> file time
        assert_eq!(recording_date(r"F:\Movies\2012\film.mkv", m), m);
        assert_eq!(recording_date(r"F:\Movies\film.mkv", m), m);
    }

    #[test]
    fn vr_tags() {
        let mut m = MkvInfo::default();
        assert_eq!(vr_label(&m), "");
        assert_eq!(skybox_vr_tag(&m), "");
        m.stereo_mode = 1;
        assert_eq!(vr_label(&m), "SBS");
        assert_eq!(skybox_vr_tag(&m), "");
        m.projection_type = 1;
        m.width = 5760;
        m.height = 2880; // per-eye 1:1 -> 180
        assert_eq!(vr_label(&m), "180° Fisheye SBS");
        assert_eq!(skybox_vr_tag(&m), "LR_180_FISHEYE");
        m.width = 7680;
        m.height = 1920; // per-eye 2:1 -> 360
        assert_eq!(skybox_vr_tag(&m), "LR_360");
        m.has_projection_bounds = true;
        m.bound_left = 0x4000_0000;
        m.bound_right = 0x4000_0000;
        assert_eq!(skybox_vr_tag(&m), "LR_180_FISHEYE");
        m.bound_left = 0;
        m.bound_right = 0;
        m.stereo_mode = 3;
        assert_eq!(skybox_vr_tag(&m), "TB_360");
        assert_eq!(vr_label(&m), "360° TB");
        m.stereo_mode = 0;
        assert_eq!(skybox_vr_tag(&m), "2D_360");
        assert_eq!(vr_label(&m), "360°");
    }

    const BROWSE: &str = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
<u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>RjpcYQ</ObjectID>
<BrowseFlag>BrowseDirectChildren</BrowseFlag><Filter>*</Filter><StartingIndex>20</StartingIndex>
<RequestedCount>10</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#;

    #[test]
    fn soap_parsing() {
        let b = parse_browse(BROWSE);
        assert_eq!(b, BrowseRequest { object_id: "RjpcYQ".into(), flag: "BrowseDirectChildren".into(), start: 20, count: 10 });
        // namespaced args, entities, missing/zero count
        let ns = "<m:Browse><m:ObjectID> a&amp;b </m:ObjectID><m:BrowseFlag>BrowseMetadata</m:BrowseFlag><m:RequestedCount>0</m:RequestedCount></m:Browse>";
        let b = parse_browse(ns);
        assert_eq!(b.object_id, "a&b");
        assert_eq!(b.flag, "BrowseMetadata");
        assert_eq!((b.start, b.count), (0, usize::MAX));
        let b = parse_browse("<x/>");
        assert_eq!(b.object_id, "0");
        assert_eq!(xml_arg("<Filter>*</Filter>", "Nope"), None);
        assert_eq!(xml_arg("<SortCriteria></SortCriteria>", "SortCriteria").as_deref(), Some(""));
    }

    #[test]
    fn action_detection() {
        let cd = "\"urn:schemas-upnp-org:service:ContentDirectory:1#";
        assert_eq!(cd_action(&format!("{cd}Browse\""), ""), CdAction::Browse);
        assert_eq!(cd_action("", BROWSE), CdAction::Browse);
        assert_eq!(cd_action(&format!("{cd}GetSystemUpdateID\""), "<u:GetSystemUpdateID/>"), CdAction::GetSystemUpdateId);
        assert_eq!(cd_action(&format!("{cd}GetSortCapabilities\""), ""), CdAction::GetSortCapabilities);
        assert_eq!(cd_action(&format!("{cd}GetSearchCapabilities\""), ""), CdAction::GetSearchCapabilities);
        assert_eq!(cd_action(&format!("{cd}Search\""), "<u:Search/>"), CdAction::Unknown);
    }

    #[test]
    fn envelopes() {
        let r = browse_response("<DIDL-Lite a=\"b\"></DIDL-Lite>", 3, 42, 7);
        assert!(r.contains("<Result>&lt;DIDL-Lite a=&quot;b&quot;&gt;&lt;/DIDL-Lite&gt;</Result>"));
        assert!(r.contains("<NumberReturned>3</NumberReturned>"));
        assert!(r.contains("<TotalMatches>42</TotalMatches>"));
        assert!(r.contains("<UpdateID>7</UpdateID>"));
        assert!(r.starts_with("<?xml version=\"1.0\"?>\n<s:Envelope"));
        let f = soap_fault(401, "Invalid Action");
        assert!(f.contains("<errorCode>401</errorCode><errorDescription>Invalid Action</errorDescription>"));
        let s = simple_cd_response("GetSystemUpdateID", "Id", "1");
        assert!(s.contains("<u:GetSystemUpdateIDResponse xmlns:u=\"urn:schemas-upnp-org:service:ContentDirectory:1\"><Id>1</Id></u:GetSystemUpdateIDResponse>"));
        assert!(PROTOCOL_INFO_RESPONSE.contains("http-get:*:video/x-matroska:*"));
    }

    #[test]
    fn didl_container() {
        assert_eq!(
            container_xml("RjpcYQ", "0", "Tom & Jerry"),
            r#"<container id="RjpcYQ" parentID="0" restricted="1" searchable="0"><dc:title>Tom &amp; Jerry</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#
        );
    }

    #[test]
    fn didl_video_item_plain() {
        let info = MkvInfo { width: 1920, height: 1080, ..Default::default() };
        let x = video_item_xml(&VideoItem {
            id: "QUJD.1f-2a",
            parent_id: "PARENT",
            path: r"F:\StripChat\model\2025\March\07 a&b.mkv",
            base_url: "http://192.168.1.5:8200",
            info: &info,
            live: false,
            size: 123456,
            duration_sec: 3725.0,
            date: dt(2025, 3, 7, 1, 2, 3),
        });
        assert_eq!(
            x,
            concat!(
                r#"<item id="QUJD.1f-2a" parentID="PARENT" restricted="1">"#,
                "<dc:title>07 a&amp;b</dc:title>",
                "<upnp:class>object.item.videoItem</upnp:class>",
                "<dc:date>2025-03-07T01:02:03</dc:date>",
                r#"<upnp:albumArtURI dlna:profileID="JPEG_TN">http://192.168.1.5:8200/thumb/QUJD.1f-2a?r=2</upnp:albumArtURI>"#,
                "<upnp:icon>http://192.168.1.5:8200/thumb/QUJD.1f-2a?r=2</upnp:icon>",
                r#"<res protocolInfo="http-get:*:video/x-matroska:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000" size="123456" duration="1:02:05" resolution="1920x1080">"#,
                "http://192.168.1.5:8200/media/QUJD.1f-2a/07%20a%26b.mkv</res>",
                "</item>"
            )
        );
    }

    #[test]
    fn didl_video_item_live_vr() {
        let info = MkvInfo { width: 5760, height: 2880, stereo_mode: 1, projection_type: 1, ..Default::default() };
        let x = video_item_xml(&VideoItem {
            id: "ID.live-1",
            parent_id: "0",
            path: r"F:\Stripchat VR\m\rec.mkv",
            base_url: "http://h:1",
            info: &info,
            live: true,
            size: 0,
            duration_sec: 0.0,
            date: dt(2026, 1, 1, 0, 0, 0),
        });
        assert!(x.contains("<dc:title>● LIVE rec</dc:title>"));
        assert!(x.contains(r#"00000" resolution="5760x2880">http://h:1/media/ID.live-1/rec_LR_180_FISHEYE.mkv?live=1</res>"#));
        assert!(!x.contains("size=") && !x.contains("duration="));
    }

    #[test]
    fn description_and_scpd() {
        let d = description_xml("My <Lib>", "uuid:1234");
        assert!(d.contains("<friendlyName>My &lt;Lib&gt;</friendlyName>"));
        assert!(d.contains("<UDN>uuid:1234</UDN>"));
        assert!(d.contains("<deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>"));
        assert!(d.contains("<controlURL>/cd/control</controlURL>") && d.contains("<controlURL>/cm/control</controlURL>"));
        assert!(d.contains("<dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>"));
        assert!(CONTENT_DIRECTORY_SCPD.contains("<name>Browse</name>"));
        assert!(CONNECTION_MANAGER_SCPD.contains("<name>GetProtocolInfo</name>"));
    }

    #[test]
    fn admin_page_lists_roots() {
        let p = admin_page(&[("F:\\A&B".into(), true), ("G:\\gone".into(), false)], "Movies", "10.0.0.2", 8201, "Not a folder: x");
        assert!(p.contains("<title>Movies · StreaDLNA</title>"));
        assert!(p.contains("<code>10.0.0.2:8201</code>"));
        assert!(p.contains("<div class=\"path\">F:\\A&amp;B</div>"));
        assert!(p.contains("value=\"G:\\gone\""));
        assert_eq!(p.matches("badge gone\">missing").count(), 1);
        assert!(p.contains("<div class=\"err\">⚠ Not a folder: x</div>"));
        let empty = admin_page(&[], "X", "1.1.1.1", 1, "");
        assert!(empty.contains("No folders yet") && !empty.contains("class=\"err\""));
    }
}
