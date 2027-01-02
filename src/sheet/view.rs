//! fork: showing a file named on the sheet in the browser itself.
//!
//! On this machine a click opens the file with its application (`paths`). On
//! a phone that would open it on a screen the user is not looking at, so the
//! file is sent to the phone instead: pictures, video, sound, PDF, and
//! anything that is text. Nothing is sent as a type that could run script on
//! the sheet's origin.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::{FileBody, HttpResponse};

const TEXT: &str = "text/plain; charset=utf-8";

pub(super) fn view(path: &Path, range: Option<&str>) -> HttpResponse {
    if path.is_dir() {
        return refusal(415, "フォルダはスマホでは開けません。");
    }
    let opened = File::open(path).and_then(|file| {
        let len = file.metadata()?.len();
        Ok((file, len))
    });
    let Ok((mut file, len)) = opened else {
        return refusal(404, "ファイルを読めませんでした。");
    };
    let content_type = match media_type(path) {
        Some(content_type) => content_type,
        None if is_text(&mut file) => TEXT,
        None => return refusal(415, "この種類のファイルはスマホでは表示できません。"),
    };
    // Phones only play video from a server that answers ranges.
    let (status, start, count) = match range.and_then(|range| parse_range(range, len)) {
        None => (200, 0, len),
        Some(Some((start, end))) => (206, start, end - start + 1),
        Some(None) => {
            let mut response = refusal(416, "範囲が正しくありません。");
            response.headers = format!("Content-Range: bytes */{len}\r\n");
            return response;
        }
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return refusal(404, "ファイルを読めませんでした。");
    }
    let mut headers = "Accept-Ranges: bytes\r\n".to_string();
    if status == 206 {
        headers.push_str(&format!(
            "Content-Range: bytes {start}-{}/{len}\r\n",
            start + count - 1
        ));
    }
    HttpResponse {
        status,
        content_type,
        body: Vec::new(),
        file: Some(FileBody { file, count }),
        headers,
    }
}

/// Shown as a page of its own, so plain text rather than JSON.
pub(super) fn refusal(status: u16, message: &str) -> HttpResponse {
    HttpResponse {
        status,
        content_type: TEXT,
        body: message.as_bytes().to_vec(),
        file: None,
        headers: String::new(),
    }
}

fn media_type(path: &Path) -> Option<&'static str> {
    if let Some(image) = crate::board::image_content_type(&path.to_string_lossy()) {
        return Some(image);
    }
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "pdf" => "application/pdf",
        _ => return None,
    })
}

fn is_text(file: &mut File) -> bool {
    let mut start = Vec::new();
    if file.take(8192).read_to_end(&mut start).is_err() || start.contains(&0) {
        return false;
    }
    match std::str::from_utf8(&start) {
        Ok(_) => true,
        // Only cut in the middle of a character.
        Err(err) => err.error_len().is_none(),
    }
}

/// The first and last byte asked for; the inner `None` is a range outside
/// the file, the outer one a header to ignore.
fn parse_range(range: &str, len: u64) -> Option<Option<(u64, u64)>> {
    let (start, end) = range.trim().strip_prefix("bytes=")?.split_once('-')?;
    let last = len.checked_sub(1);
    if start.is_empty() {
        let count = end.parse::<u64>().ok()?;
        return Some(
            last.filter(|_| count > 0)
                .map(|last| (len.saturating_sub(count), last)),
        );
    }
    let start = start.parse::<u64>().ok()?;
    let end = match end {
        "" => u64::MAX,
        end => end.parse::<u64>().ok()?,
    };
    if end < start {
        return None;
    }
    Some(
        last.filter(|last| start <= *last)
            .map(|last| (start, end.min(last))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(response: &HttpResponse) -> String {
        let mut out = Vec::new();
        response.write_to(&mut out).unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn ranges_follow_the_file() {
        assert_eq!(parse_range("bytes=0-1", 10), Some(Some((0, 1))));
        assert_eq!(parse_range("bytes=4-", 10), Some(Some((4, 9))));
        assert_eq!(parse_range("bytes=4-99", 10), Some(Some((4, 9))));
        assert_eq!(parse_range("bytes=-3", 10), Some(Some((7, 9))));
        assert_eq!(parse_range("bytes=10-", 10), Some(None));
        assert_eq!(parse_range("bytes=0-", 0), Some(None));
        for ignored in ["bytes=0-1,4-5", "bytes=5-2", "lines=1-2", "bytes=x-"] {
            assert_eq!(parse_range(ignored, 10), None, "{ignored}");
        }
    }

    #[test]
    fn a_part_of_a_video_is_sent_and_pages_are_sent_as_text() {
        let dir = std::env::temp_dir().join(format!("herdr-sheet-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("a.mp4");
        std::fs::write(&video, "0123456789").unwrap();
        let part = sent(&view(&video, Some("bytes=2-4")));
        assert!(part.starts_with("HTTP/1.1 206 "), "{part}");
        assert!(part.contains("Content-Range: bytes 2-4/10\r\n"), "{part}");
        assert!(part.contains("Content-Length: 3\r\n"), "{part}");
        assert!(part.ends_with("\r\n\r\n234"), "{part}");
        assert_eq!(view(&video, Some("bytes=10-")).status, 416);

        let page = dir.join("a.html");
        std::fs::write(&page, "<script>1</script>").unwrap();
        let whole = view(&page, None);
        assert_eq!((whole.status, whole.content_type), (200, TEXT));
        assert!(sent(&whole).ends_with("<script>1</script>"));

        let binary = dir.join("a.bin");
        std::fs::write(&binary, [0u8, 1, 2]).unwrap();
        assert_eq!(view(&binary, None).status, 415);
        assert_eq!(view(&dir, None).status, 415);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
