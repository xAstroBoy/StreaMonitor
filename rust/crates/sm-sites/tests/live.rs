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
