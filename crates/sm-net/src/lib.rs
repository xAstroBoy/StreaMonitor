//! Networking for StreaMonitor: browser-impersonating HTTP client, proxy
//! pool, M3U8 parser and StripChat Mouflon key handling.

pub mod http_client;
pub mod m3u8;
pub mod mouflon;
pub mod proxy_pool;

pub use http_client::{
    host_of, parse_retry_after, proxy_uri, url_encode, ByteStream, HttpClient, HttpError, HttpRequest, HttpResponse,
    Method, RateLimiter, StreamingResponse,
};
pub use m3u8::{
    ByteRange, HlsAudioRendition, HlsMasterPlaylist, HlsMediaPlaylist, HlsPart, HlsPreloadHint,
    HlsSegment,
};
pub use mouflon::{is_cpa_advert, MouflonInfo, MouflonKeys};
pub use proxy_pool::{PooledProxy, ProxyPool};
