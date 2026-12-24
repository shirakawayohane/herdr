//! fork: files named on the question sheet, opened with a click.
//!
//! A browser neither follows `file://` links from a web page nor can tell
//! which text is a path, so the page sends the text that may start with one
//! and Herdr answers with the part that names an existing file. A click asks
//! Herdr to open it, like ctrl+click on a path in a pane.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const FILE_SCHEME: &str = "file://";
/// Opening one of these runs it. The text comes from an agent, so a click
/// only shows it in the file manager.
const RUNS_WHEN_OPENED: &[&str] = &[
    "action", "app", "appimage", "bat", "cmd", "com", "command", "desktop", "exe", "fileloc",
    "inetloc", "jar", "lnk", "mpkg", "msi", "pkg", "ps1", "scptd", "terminal", "tool", "vbs",
    "workflow",
];

/// The longest start of `text` that names an existing file or directory, as
/// its length in bytes and the file. Paths may contain spaces and Japanese,
/// and Japanese prose follows a path without a space, so only the file system
/// can tell where one ends. Relative paths are tried against each of `bases`.
pub(super) fn find(text: &str, bases: &[PathBuf]) -> Option<(usize, PathBuf)> {
    if text.starts_with(['/', '~']) || text.starts_with(FILE_SCHEME) {
        return find_in(text, Path::new(""));
    }
    let mut found: Option<(usize, PathBuf)> = None;
    for base in bases {
        if let Some(candidate) = find_in(text, base) {
            if found.as_ref().is_none_or(|(len, _)| candidate.0 > *len) {
                found = Some(candidate);
            }
        }
    }
    found
}

fn find_in(text: &str, base: &Path) -> Option<(usize, PathBuf)> {
    let scheme = if text.starts_with(FILE_SCHEME) {
        FILE_SCHEME.len()
    } else {
        0
    };
    // Past a segment that is no directory nothing can exist, which leaves
    // only the ends within one segment to look at.
    let (mut from, mut to) = (scheme, text.len());
    for (at, _) in text[scheme..].match_indices('/') {
        let at = scheme + at;
        if at > scheme && !to_path(&text[..at], base).is_dir() {
            to = at;
            break;
        }
        from = at + 1;
    }
    (from..=to)
        .rev()
        .filter(|end| text.is_char_boundary(*end) && ends_a_path(text, *end))
        .map(|end| (end, to_path(&text[..end], base)))
        .find(|(_, path)| path.exists())
}

fn to_path(text: &str, base: &Path) -> PathBuf {
    match text.strip_prefix(FILE_SCHEME) {
        Some(encoded) => PathBuf::from(super::percent_decode(encoded)),
        None => base.join(crate::worktree::expand_tilde_path(text)),
    }
}

/// Whether a path could end at `end`, rather than being the start of a longer
/// name that does not exist (`/a/movie` in `/a/movie.mp4`).
fn ends_a_path(text: &str, end: usize) -> bool {
    let (path, rest) = text.split_at(end);
    let Some(last) = path.chars().next_back() else {
        return false;
    };
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if last.is_whitespace() || name.chars().all(|ch| ch == '.') || !path.contains(['/', '.']) {
        return false;
    }
    let in_name = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let mut rest = rest.chars();
    match rest.next() {
        None => true,
        Some('/') => false,
        Some('.' | '-') if rest.next().is_some_and(in_name) => false,
        Some(next) if last == '/' => !next.is_alphanumeric() && !matches!(next, '.' | '_' | '-'),
        Some(next) => !(in_name(next) && (last.is_alphanumeric() || last == '_')),
    }
}

/// The file that all of `target` names: a path the page was given by `find`,
/// or the target of a Markdown link, which may end in a line number and may
/// be percent-encoded.
pub(super) fn exact(target: &str, bases: &[PathBuf]) -> Option<PathBuf> {
    let whole = Path::new(target);
    if whole.is_absolute() && whole.exists() {
        return Some(whole.to_path_buf());
    }
    let named = |target: &str| {
        let (len, path) = find(target, bases)?;
        let rest = &target[len..];
        let line = rest.strip_prefix(':').is_some_and(|line| {
            line.chars()
                .all(|ch| ch.is_ascii_digit() || ":-".contains(ch))
        });
        (rest.is_empty() || line || rest.starts_with('#')).then_some(path)
    };
    named(target).or_else(|| named(&super::percent_decode(target)))
}

fn runs_when_opened(path: &Path) -> bool {
    // A link to an application is the application.
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    match path.extension() {
        Some(extension) => RUNS_WHEN_OPENED
            .iter()
            .any(|runs| extension.eq_ignore_ascii_case(runs)),
        None => path.is_file() && executable(&path),
    }
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|file| file.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Opened {
    WithApp,
    /// Only shown where it is, in the file manager.
    Shown,
}

/// Opens `path` with its default application, or shows it in the file manager
/// when that would run it or no application opens it.
pub(super) fn open(path: &Path) -> Result<Opened, String> {
    let url = crate::app::actions::file_url(path);
    if !runs_when_opened(path) && finished_well(crate::platform::open_url(&url)) {
        return Ok(Opened::WithApp);
    }
    if finished_well(show(path)) {
        return Ok(Opened::Shown);
    }
    Err("ファイルを開けませんでした。".into())
}

#[cfg(target_os = "macos")]
fn show(path: &Path) -> std::io::Result<Option<std::process::Child>> {
    crate::platform::reveal_file_in_finder(&crate::app::actions::file_url(path)).map(Some)
}

#[cfg(not(target_os = "macos"))]
fn show(path: &Path) -> std::io::Result<Option<std::process::Child>> {
    let folder = path.parent().unwrap_or(path);
    crate::platform::open_url(&crate::app::actions::file_url(folder))
}

/// Openers return at once; one still running after a moment has become the
/// application itself, which counts as opened.
fn finished_well(opener: std::io::Result<Option<std::process::Child>>) -> bool {
    let mut child = match opener {
        Ok(Some(child)) => child,
        Ok(None) => return true,
        Err(_) => return false,
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return false,
        }
    }
    let _ = crate::thread_spawn::spawn_named("herdr-sheet-open", move || child.wait());
    true
}

/// The last part of a path, for messages.
pub(super) fn name(path: &Path) -> String {
    match path.components().next_back() {
        Some(Component::Normal(name)) => name.to_string_lossy().into_owned(),
        _ => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("herdr-{name}-{}", std::process::id()));
            for sub in ["src", "動画 集", "clip"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            for file in ["a.mp4", "動画 集/完成 版（1）.mp4", "src/main.rs", "run"] {
                std::fs::write(dir.join(file), b"x").unwrap();
            }
            Self(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_path_ends_where_the_file_system_says() {
        let folder = Folder::new("sheet-paths");
        let dir = folder.0.display().to_string();
        let bases = [PathBuf::from("/nonexistent"), folder.0.clone()];
        let matched = |text: &str| find(text, &bases).map(|(len, _)| text[..len].to_string());
        let full = |rest: &str| Some(format!("{dir}/{rest}"));

        assert_eq!(matched(&format!("{dir}/a.mp4")), full("a.mp4"));
        assert_eq!(matched(&format!("{dir}/a.mp4です。")), full("a.mp4"));
        assert_eq!(matched(&format!("{dir}/a.mp4. Next")), full("a.mp4"));
        assert_eq!(matched(&format!("{dir}/a.mp4 と {dir}/run")), full("a.mp4"));
        assert_eq!(
            matched(&format!("{dir}/src/main.rs:12")),
            full("src/main.rs")
        );
        assert_eq!(matched(&format!("{dir}/src/ に置いた")), full("src/"));
        let spaced = "動画 集/完成 版（1）.mp4";
        assert_eq!(matched(&format!("{dir}/{spaced}）を見て")), full(spaced));
        assert_eq!(
            matched("src/main.rs のとおり").as_deref(),
            Some("src/main.rs")
        );

        // Part of a name that does not exist is not that file.
        assert_eq!(matched(&format!("{dir}/clip.mp4")), None);
        assert_eq!(matched(&format!("{dir}/clip-2")), None);
        assert_eq!(matched(&format!("{dir}/clips")), None);
        assert_eq!(matched(&format!("{dir}/src/none.rs")), None);
        assert_eq!(matched("src"), None);
        assert_eq!(matched(".. / ./ ."), None);
        assert_eq!(matched("/ と"), None);

        let url = crate::app::actions::file_url(&folder.0.join(spaced));
        let (len, path) = find(&format!("{url} を見て"), &[]).unwrap();
        assert_eq!((len, path), (url.len(), folder.0.join(spaced)));
    }

    #[test]
    fn a_link_target_has_to_name_the_file_as_a_whole() {
        let folder = Folder::new("sheet-exact");
        let bases = [folder.0.clone()];
        let main = Some(folder.0.join("src/main.rs"));
        assert_eq!(exact("src/main.rs", &bases), main);
        assert_eq!(
            exact("./src/main.rs:3-9", &bases).map(|p| p.exists()),
            Some(true)
        );
        assert_eq!(exact("src/main.rs#L3", &bases), main);
        assert_eq!(exact("src%2Fmain.rs", &bases), main);
        assert_eq!(exact("src/main.rs と a.mp4", &bases), None);
        assert_eq!(exact("src/none.rs", &bases), None);
    }

    #[test]
    fn what_would_run_is_only_shown() {
        let folder = Folder::new("sheet-runs");
        assert!(!runs_when_opened(&folder.0.join("a.mp4")));
        assert!(!runs_when_opened(&folder.0));
        assert!(runs_when_opened(&folder.0.join("Some.APP")));
        assert!(runs_when_opened(&folder.0.join("x.command")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let run = folder.0.join("run");
            assert!(!runs_when_opened(&run));
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(runs_when_opened(&run));
            let link = folder.0.join("link.mp4");
            std::os::unix::fs::symlink(&run, &link).unwrap();
            assert!(runs_when_opened(&link));
        }
    }
}
