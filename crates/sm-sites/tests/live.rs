//! Live checks against the real sites. Ignored by default:
//!
//! ```text
//! cargo test -p sm-sites --test live -- --ignored --test-threads 4
//! cargo test -p sm-sites --test live -- --ignored chaturbate
//! ```
//!
//! Each test finds a model in public chat through the site's own listing,
//! checks its status, resolves the stream (master playlist, variant
//! selection, media playlist, one segment) and checks that a name that
//! does not exist is reported as such. A site where nobody is in public
//! chat skips the stream part without failing.

use sm_sites::probe::{self, Outcome};

async fn check(site: &str) {
    let entry = sm_sites::find(site).unwrap_or_else(|| panic!("unknown site {site}"));
    let report = probe::probe_site(entry, &probe::default_context()).await;
    println!("{report}");
    let failed: Vec<String> = report
        .steps
        .iter()
        .filter(|s| s.outcome == Outcome::Fail)
        .map(|s| format!("{}: {}", s.name, s.detail))
        .collect();
    assert!(failed.is_empty(), "{site}: {}", failed.join("; "));
}

macro_rules! live_tests {
    ($($name:ident => $site:literal),+ $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread")]
            #[ignore = "talks to the real site"]
            async fn $name() {
                check($site).await;
            }
        )+
    };
}

live_tests! {
    amateurtv => "AmateurTV",
    bongacams => "BongaCams",
    cam4 => "Cam4",
    camsoda => "CamSoda",
    camscom => "CamsCom",
    chaturbate => "Chaturbate",
    cherrytv => "CherryTV",
    dreamcam => "DreamCam",
    dreamcamvr => "DreamCamVR",
    fanslylive => "FanslyLive",
    flirt4free => "Flirt4Free",
    manyvids => "ManyVids",
    myfreecams => "MyFreeCams",
    sexchathu => "SexChatHU",
    streamate => "StreaMate",
    stripchat => "StripChat",
    stripchatvr => "StripChatVR",
    xlovecam => "XLoveCam",
}

/// Chaturbate's CDN rejects clients without a browser TLS fingerprint, so
/// the stream checks only mean something while impersonation is active.
#[tokio::test]
#[ignore = "talks to the real site"]
async fn impersonation_is_active() {
    sm_net::HttpClient::global_init();
    assert!(sm_net::HttpClient::browser_impersonation_active());
}

/// The same request with and without browser emulation: both modes reach
/// the server, and only the emulated one sends Chrome's client hints.
#[tokio::test]
#[ignore = "talks to a real server"]
async fn plain_mode_drops_the_browser_fingerprint() {
    let http = sm_net::HttpClient::new();
    http.set_default_user_agent("sm-net-test/1.0");
    let url = "https://tls.browserleaks.com/json";
    let emulated = http.execute(&sm_net::HttpRequest::get(url).timeout(20)).await;
    let plain = http.execute(&sm_net::HttpRequest::get(url).timeout(20).plain()).await;
    assert!(emulated.ok() && plain.ok(), "HTTP {} / {}", emulated.status, plain.status);
    let field = |r: &sm_net::HttpResponse, key: &str| {
        r.json().ok().and_then(|j| j.get(key).and_then(|v| v.as_str().map(str::to_string))).unwrap_or_default()
    };
    assert!(field(&emulated, "user_agent").contains("Chrome/"), "{}", field(&emulated, "user_agent"));
    assert_eq!(field(&plain, "user_agent"), "sm-net-test/1.0");
    assert_ne!(field(&emulated, "ja3_hash"), field(&plain, "ja3_hash"));

    // Per-client switch
    http.set_emulation(false);
    assert!(!http.emulation_enabled());
    let off = http.execute(&sm_net::HttpRequest::get(url).timeout(20)).await;
    assert_eq!(field(&off, "user_agent"), "sm-net-test/1.0");
}
