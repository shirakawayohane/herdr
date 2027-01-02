//! fork: reaching the question sheets from a phone.
//!
//! The listener stays on loopback. A tunnel running on this machine (one that
//! makes the user sign in first) forwards a public name to it, and that name
//! is written to a file in the data directory. Requests for any other name
//! are still refused, and the secret in the path is still needed.

use std::path::Path;

use serde_json::{json, Value};

const HOST_FILE: &str = "sheet-phone-host";

/// The name the tunnel serves the sheets under, if there is one. Read for
/// every request, so setting it up needs no restart.
pub(super) fn host() -> Option<String> {
    read_host(&crate::session::data_dir().join(HOST_FILE))
}

fn read_host(path: &Path) -> Option<String> {
    let host = std::fs::read_to_string(path)
        .ok()?
        .trim()
        .to_ascii_lowercase();
    let plain = host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        });
    // An address would let the sheets be used without the tunnel's sign-in.
    (plain && host.parse::<std::net::Ipv4Addr>().is_err()).then_some(host)
}

/// The address and its QR code, as the outline of an SVG `size` units wide.
pub(super) fn code(url: &str) -> Option<Value> {
    use qrcodegen::{QrCode, QrCodeEcc};
    let code = QrCode::encode_text(url, QrCodeEcc::Medium).ok()?;
    let size = code.size();
    let mut outline = String::new();
    for y in 0..size {
        for x in 0..size {
            if code.get_module(x, y) {
                outline.push_str(&format!("M{x} {y}h1v1h-1z"));
            }
        }
    }
    Some(json!({ "url": url, "size": size, "outline": outline }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_host_name_is_taken_from_the_file() {
        let dir = std::env::temp_dir().join(format!("herdr-sheet-phone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(HOST_FILE);
        assert_eq!(read_host(&path), None);
        for (text, host) in [
            ("Sheet.Example.com\n", Some("sheet.example.com")),
            ("https://sheet.example.com", None),
            ("sheet.example.com:80", None),
            ("192.168.1.2", None),
            ("localhost", None),
            ("", None),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(read_host(&path).as_deref(), host, "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_sheet_address_fits_a_code() {
        let url = format!("https://sheet.example.com/{}/w1:p2", "a".repeat(32));
        let code = code(&url).unwrap();
        assert_eq!(code["url"], url);
        assert!(code["size"].as_i64().unwrap() >= 21);
    }
}
