//! TLS setup (port of ssl_cert_gen.h): a self-signed certificate is
//! generated on first use and kept next to the settings.

use crate::TlsMode;
use anyhow::Context;
use axum_server::tls_rustls::RustlsConfig;
use std::net::{IpAddr, UdpSocket};
use std::path::Path;

pub const CERT_FILE: &str = "web_cert.pem";
pub const KEY_FILE: &str = "web_key.pem";

/// Address of the interface that routes to the internet (no packet is sent).
pub fn local_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then(|| ip.to_string())
}

/// Certificate for localhost, the machine name and its LAN address,
/// valid for ten years. Returns (cert PEM, key PEM).
pub fn generate_self_signed() -> anyhow::Result<(String, String)> {
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string(), "::1".to_string()];
    if let Some(ip) = local_ip() {
        names.push(ip);
    }
    if let Some(host) = std::env::var_os("COMPUTERNAME").or_else(|| std::env::var_os("HOSTNAME")).and_then(|h| h.into_string().ok()) {
        if !host.is_empty() && host.is_ascii() && !names.contains(&host) && host.parse::<IpAddr>().is_err() {
            names.push(host.to_lowercase());
        }
    }
    let mut params = rcgen::CertificateParams::new(names).context("certificate parameters")?;
    params.distinguished_name.push(rcgen::DnType::CommonName, "StreaMonitor");
    params.distinguished_name.push(rcgen::DnType::OrganizationName, "StreaMonitor");
    let now = std::time::SystemTime::now();
    params.not_before = (now - std::time::Duration::from_secs(86400)).into();
    params.not_after = (now + std::time::Duration::from_secs(3650 * 86400)).into();
    let key = rcgen::KeyPair::generate().context("key generation")?;
    let cert = params.self_signed(&key).context("certificate signing")?;
    Ok((cert.pem(), key.serialize_pem()))
}

async fn self_signed(dir: &Path) -> anyhow::Result<RustlsConfig> {
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let (cert, key) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
    if cert.is_file() && key.is_file() {
        match RustlsConfig::from_pem_file(&cert, &key).await {
            Ok(c) => return Ok(c),
            Err(e) => tracing::warn!("Stored web certificate is unusable ({e}); generating a new one"),
        }
    }
    let (cert_pem, key_pem) = generate_self_signed()?;
    // Keeping the files lets a browser remember the exception; serving
    // works without them too.
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&cert, &cert_pem)).and_then(|_| std::fs::write(&key, &key_pem)) {
        tracing::warn!("Could not store the web certificate in {}: {e}", dir.display());
    } else {
        tracing::info!("Generated self-signed web certificate: {}", cert.display());
    }
    RustlsConfig::from_pem(cert_pem.into_bytes(), key_pem.into_bytes()).await.context("loading the generated certificate")
}

pub async fn load(mode: &TlsMode) -> anyhow::Result<RustlsConfig> {
    // More than one crypto backend may be linked into the final binary;
    // pick ring explicitly (an error only means one is installed already).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    match mode {
        TlsMode::Off => anyhow::bail!("TLS is off"),
        TlsMode::SelfSigned { dir } => self_signed(dir).await,
        TlsMode::Files { cert, key } => RustlsConfig::from_pem_file(cert, key)
            .await
            .with_context(|| format!("web: cannot load certificate {} / key {}", cert.display(), key.display())),
    }
}
