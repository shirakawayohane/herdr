//! fork: images the user pastes on the question sheet.
//!
//! An agent's prompt is text, so a pasted image is saved to a file and the
//! message names it as `![画像](<path>)`, which the agent opens itself. The
//! files are kept for a month: a message may be read long after it was sent.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tracing::warn;

const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CAPTION: &str = "![画像](";
const HINT: &str = "（「![画像](パス)」の行は、ユーザーが質問シートに貼った画像です。\
                    そのパスのファイルを開いて、見てから進めてください。）";

pub(super) fn dir() -> PathBuf {
    crate::session::data_dir().join("sheet-images")
}

/// The file extension for the image formats agents and browsers both read,
/// told from the bytes themselves.
fn extension(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
        _ => None,
    }
}

/// Saves a pasted image and returns its path. The same image pasted again is
/// the same file.
pub(super) fn store(dir: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let extension =
        extension(bytes).ok_or("この形式の画像は貼れません（PNG・JPEG・GIF・WebP だけです）。")?;
    let name = Sha256::digest(bytes)[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let path = dir.join(format!("{name}.{extension}"));
    let written = (|| {
        std::fs::create_dir_all(dir)?;
        remove_old(dir);
        let temporary = path.with_extension(format!("{extension}.tmp"));
        let mut file = super::create_private(&temporary)?;
        file.write_all(bytes)?;
        std::fs::rename(&temporary, &path)
    })();
    written.map_err(|err: std::io::Error| {
        warn!(path = %path.display(), err = %err, "could not save an image pasted on the question sheet");
        format!("画像を保存できませんでした: {err}")
    })?;
    Ok(path)
}

fn remove_old(dir: &Path) {
    for entry in std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let old = entry
            .metadata()
            .and_then(|file| file.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > KEEP));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether the path is a file `store` wrote, and not merely one that a
/// request names.
pub(super) fn owns(dir: &Path, path: &str) -> bool {
    let path = Path::new(path);
    path.parent() == Some(dir) && path.file_name().is_some() && path.is_file()
}

/// `text`, cut to `max_chars` with the images' lines after it, which are
/// never cut.
pub(super) fn append(text: &str, images: &[String], max_chars: usize) -> String {
    let lines = images
        .iter()
        .map(|path| format!("{CAPTION}{path})"))
        .collect::<Vec<_>>()
        .join("\n");
    let room = max_chars.saturating_sub(lines.chars().count() + 1);
    let text = text.trim().chars().take(room).collect::<String>();
    [text, lines]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Tells the agent what the image lines are, when there are any.
pub(super) fn with_hint(message: &str) -> String {
    if message.contains(CAPTION) {
        format!("{message}\n\n{HINT}")
    } else {
        message.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_images_are_saved_by_content_and_only_they_are_owned() {
        let dir = std::env::temp_dir().join(format!("herdr-sheet-paste-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let png = b"\x89PNG\r\n\x1a\nrest";
        let path = store(&dir, png).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), png);
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(store(&dir, png).unwrap(), path);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert!(store(&dir, b"<svg onload=alert(1)>").is_err());

        assert!(owns(&dir, path.to_str().unwrap()));
        assert!(!owns(&dir, dir.join("gone.png").to_str().unwrap()));
        let escaped = format!("{}/../{}", dir.display(), "x.png");
        std::fs::write(&escaped, png).unwrap();
        assert!(!owns(&dir, &escaped));
        let _ = std::fs::remove_file(escaped);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn image_lines_survive_the_cut_and_are_explained() {
        let images = ["/a.png".to_string()];
        assert_eq!(append("あいうえお", &images, 17), "あいう\n![画像](/a.png)");
        assert_eq!(append(" ", &images, 100), "![画像](/a.png)");
        assert_eq!(append("本文", &[], 100), "本文");
        assert_eq!(with_hint("本文"), "本文");
        assert!(with_hint("![画像](/a.png)").contains("開いて"));
    }
}
