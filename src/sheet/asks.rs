//! fork: which question on the sheet is which, across the agent's edits.
//!
//! The agent replaces its whole board on every `update_board`, and often
//! rewords a question it keeps, or takes every question down while it works
//! on an answer and puts the rest back later. Drafts and chats tied to a
//! question's text would be lost each time. The sheet therefore gives each
//! question a key that follows it: the text it had when first seen. A later
//! board keeps a key when a question's text is unchanged, or close enough to
//! a question that disappeared (its text or its detail). A question taken
//! off the board is remembered for a while, so the user's draft and chat for
//! it survive, and it can still be answered.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

const STATE_FILE: &str = "sheet-asks.json";
/// How long a question taken off the board keeps its draft and chat.
const KEEP_LEFT_SECS: u64 = 24 * 60 * 60;
/// Questions of panes nobody has looked at for this long are forgotten.
const FORGET_SECS: u64 = 14 * 24 * 60 * 60;
const MAX_PER_PANE: usize = 100;
/// How alike a new question's text must be to a question that disappeared.
const SAME_TEXT: f64 = 0.5;
/// How alike its detail must be, when the text alone is not.
const SAME_DETAIL: f64 = 0.7;
/// Details shorter than this say too little to identify a question.
const MIN_DETAIL_CHARS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Known {
    pane_id: String,
    key: String,
    /// The question as last seen.
    ask: Value,
    /// When it left the board; `None` while it is on it.
    #[serde(default)]
    left_at: Option<u64>,
    /// An answer to it was sent. Kept only so a question asked again later
    /// gets a key of its own, not the answered one's sent draft.
    #[serde(default)]
    answered: bool,
    #[serde(default)]
    seen_at: u64,
}

impl Known {
    fn text(&self) -> &str {
        text_of(&self.ask)
    }

    fn kept_off_board(&self) -> bool {
        self.left_at.is_some() && !self.answered
    }
}

/// The pane's questions, each with its key.
#[derive(Debug, Default)]
pub(super) struct Tracked {
    /// What the board shows, in its order.
    pub(super) on_board: Vec<(String, Value)>,
    /// Questions taken off the board, unanswered, most recent first.
    pub(super) left: Vec<(String, Value)>,
}

impl Tracked {
    pub(super) fn keys(&self) -> Vec<&str> {
        self.on_board
            .iter()
            .chain(&self.left)
            .map(|(key, _)| key.as_str())
            .collect()
    }

    /// The question a key names now.
    pub(super) fn question(&self, key: &str) -> Option<&str> {
        self.on_board
            .iter()
            .chain(&self.left)
            .find(|(known, _)| known == key)
            .map(|(_, ask)| text_of(ask))
    }
}

pub(super) struct Asks {
    /// `None` keeps nothing on disk (tests).
    path: Option<PathBuf>,
    known: Mutex<Vec<Known>>,
}

pub(super) fn global() -> &'static Asks {
    static ASKS: OnceLock<Asks> = OnceLock::new();
    ASKS.get_or_init(|| Asks::open(Some(crate::session::data_dir().join(STATE_FILE))))
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

fn text_of(ask: &Value) -> &str {
    ask.get("text").and_then(Value::as_str).unwrap_or_default()
}

fn detail_of(ask: &Value) -> &str {
    ask.get("detail")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

impl Asks {
    pub(super) fn open(path: Option<PathBuf>) -> Self {
        let known = path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Vec<Known>>(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            known: Mutex::new(known),
        }
    }

    fn known(&self) -> MutexGuard<'_, Vec<Known>> {
        self.known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save(&self, known: &[Known]) {
        let Some(path) = &self.path else {
            return;
        };
        let result = (|| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let temporary = path.with_extension("json.tmp");
            let mut file = super::create_private(&temporary)?;
            file.write_all(&serde_json::to_vec(known).map_err(std::io::Error::other)?)?;
            file.sync_all()?;
            std::fs::rename(&temporary, path)
        })();
        if let Err(err) = result {
            warn!(path = %path.display(), err = %err, "could not save the question sheet's questions");
        }
    }

    /// Matches the pane's board to the questions seen before.
    pub(super) fn track(&self, pane_id: &str, asks: &[Value], now: u64) -> Tracked {
        let mut known = self.known();
        let before = serde_json::to_vec(&*known).unwrap_or_default();

        known.retain(|entry| {
            let forgotten = now.saturating_sub(entry.seen_at) > FORGET_SECS;
            let expired = entry
                .left_at
                .is_some_and(|left_at| now.saturating_sub(left_at) > KEEP_LEFT_SECS);
            !forgotten && !expired
        });
        let mine: Vec<usize> = (0..known.len())
            .filter(|&at| known[at].pane_id == pane_id)
            .collect();

        let mut matched: Vec<Option<usize>> = vec![None; asks.len()];
        let mut taken = vec![false; known.len()];
        // The same text: the question on the board first, then one that left.
        for still_on_board in [true, false] {
            for (slot, ask) in asks.iter().enumerate() {
                if matched[slot].is_some() {
                    continue;
                }
                let found = mine.iter().copied().find(|&at| {
                    let entry = &known[at];
                    !taken[at]
                        && entry.text() == text_of(ask)
                        && if still_on_board {
                            entry.left_at.is_none()
                        } else {
                            entry.kept_off_board()
                        }
                });
                if let Some(at) = found {
                    matched[slot] = Some(at);
                    taken[at] = true;
                }
            }
        }
        // A reworded question: the most alike unanswered one that is gone.
        let mut pairs = Vec::new();
        for (slot, ask) in asks.iter().enumerate() {
            if matched[slot].is_some() {
                continue;
            }
            for &at in &mine {
                if taken[at] || known[at].answered {
                    continue;
                }
                if let Some(score) = likeness(&known[at].ask, ask) {
                    pairs.push((score, slot, at));
                }
            }
        }
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, slot, at) in pairs {
            if matched[slot].is_none() && !taken[at] {
                matched[slot] = Some(at);
                taken[at] = true;
            }
        }

        for &at in &mine {
            if !taken[at] && known[at].left_at.is_none() {
                known[at].left_at = Some(now);
            }
        }
        let mut on_board = Vec::with_capacity(asks.len());
        for (slot, ask) in asks.iter().enumerate() {
            let at = match matched[slot] {
                Some(at) => at,
                None => {
                    let key = unused_key(&known, pane_id, text_of(ask));
                    known.push(Known {
                        pane_id: pane_id.to_string(),
                        key,
                        ask: Value::Null,
                        left_at: None,
                        answered: false,
                        seen_at: now,
                    });
                    known.len() - 1
                }
            };
            let entry = &mut known[at];
            entry.ask = ask.clone();
            entry.left_at = None;
            on_board.push((entry.key.clone(), ask.clone()));
        }

        // Keep the newest questions of a pane that collects too many.
        let mut left: Vec<&Known> = known
            .iter()
            .filter(|entry| entry.pane_id == pane_id && entry.left_at.is_some())
            .collect();
        left.sort_by_key(|entry| std::cmp::Reverse(entry.left_at));
        let excess: Vec<String> = left
            .iter()
            .skip(MAX_PER_PANE.saturating_sub(on_board.len()))
            .map(|entry| entry.key.clone())
            .collect();
        let left = left
            .iter()
            .filter(|entry| !entry.answered && !excess.contains(&entry.key))
            .map(|entry| (entry.key.clone(), entry.ask.clone()))
            .collect();
        known.retain(|entry| entry.pane_id != pane_id || !excess.contains(&entry.key));

        // Saved only when something other than the time changed.
        let changed = serde_json::to_vec(&*known).unwrap_or_default() != before;
        for entry in known.iter_mut().filter(|entry| entry.pane_id == pane_id) {
            entry.seen_at = now;
        }
        if changed {
            self.save(&known);
        }
        Tracked { on_board, left }
    }

    /// Records that an answer was sent to the question with this key, or, from
    /// a page that predates keys, with this text.
    pub(super) fn answered(&self, pane_id: &str, key: &str) {
        let mut known = self.known();
        let at = known
            .iter()
            .position(|entry| entry.pane_id == pane_id && entry.key == key)
            .or_else(|| {
                known.iter().position(|entry| {
                    entry.pane_id == pane_id && entry.left_at.is_none() && entry.text() == key
                })
            });
        if let Some(at) = at {
            if !known[at].answered {
                known[at].answered = true;
                self.save(&known);
            }
        }
    }

    /// The details of the questions taken off the pane's board that the
    /// sheet still shows, for the images they embed.
    pub(super) fn left_details(&self, pane_id: &str) -> Vec<String> {
        self.known()
            .iter()
            .filter(|entry| entry.pane_id == pane_id && entry.kept_off_board())
            .map(|entry| detail_of(&entry.ask).to_string())
            .collect()
    }
}

/// The text itself, or the text with a number after it when that key is in
/// use, so a question asked again after it was answered starts afresh.
fn unused_key(known: &[Known], pane_id: &str, text: &str) -> String {
    let used = |key: &str| {
        known
            .iter()
            .any(|entry| entry.pane_id == pane_id && entry.key == key)
    };
    if !used(text) {
        return text.to_string();
    }
    (2..)
        .map(|n| format!("{text} #{n}"))
        .find(|key| !used(key))
        .unwrap_or_else(|| text.to_string())
}

/// How alike two questions are, when alike enough to be the same one.
fn likeness(old: &Value, new: &Value) -> Option<f64> {
    let text = dice(text_of(old), text_of(new));
    let (old_detail, new_detail) = (detail_of(old), detail_of(new));
    let detail = if old_detail.chars().count() >= MIN_DETAIL_CHARS
        && new_detail.chars().count() >= MIN_DETAIL_CHARS
    {
        dice(old_detail, new_detail)
    } else {
        0.0
    };
    (text >= SAME_TEXT || detail >= SAME_DETAIL).then_some(text + detail)
}

/// The Dice coefficient of the two texts' character pairs, ignoring case,
/// spaces and punctuation.
fn dice(a: &str, b: &str) -> f64 {
    let grams = |text: &str| {
        let chars: Vec<char> = text
            .chars()
            .filter(|ch| ch.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        let mut counts: HashMap<(char, char), usize> = HashMap::new();
        if chars.len() == 1 {
            *counts.entry((chars[0], '\0')).or_default() += 1;
        }
        for pair in chars.windows(2) {
            *counts.entry((pair[0], pair[1])).or_default() += 1;
        }
        counts
    };
    let (a, b) = (grams(a), grams(b));
    let total: usize = a.values().sum::<usize>() + b.values().sum::<usize>();
    if total == 0 {
        return 0.0;
    }
    let shared: usize = a
        .iter()
        .map(|(gram, count)| (*count).min(b.get(gram).copied().unwrap_or_default()))
        .sum();
    (2 * shared) as f64 / total as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ask(text: &str) -> Value {
        json!({"kind": "decide", "text": text})
    }

    fn keys(tracked: &[(String, Value)]) -> Vec<&str> {
        tracked.iter().map(|(key, _)| key.as_str()).collect()
    }

    #[test]
    fn a_reworded_question_keeps_its_key_and_a_new_one_gets_its_own() {
        let asks = Asks::open(None);
        let first = asks.track(
            "p",
            &[ask("認証方式はどれにしますか？"), ask("ログの保存期間")],
            100,
        );
        assert_eq!(
            keys(&first.on_board),
            ["認証方式はどれにしますか？", "ログの保存期間"]
        );

        let second = asks.track(
            "p",
            &[
                ask("ログの保存期間"),
                ask("API の認証方式はどれにしますか？"),
                ask("デプロイ先"),
            ],
            200,
        );
        assert_eq!(
            keys(&second.on_board),
            ["ログの保存期間", "認証方式はどれにしますか？", "デプロイ先"]
        );
        assert_eq!(
            second.question("認証方式はどれにしますか？"),
            Some("API の認証方式はどれにしますか？")
        );
        assert!(second.left.is_empty());
    }

    #[test]
    fn a_question_whose_detail_stays_keeps_its_key_when_its_title_changes() {
        let asks = Asks::open(None);
        let detail = "## 背景\nいまは JWT を使っていて、更新の仕組みがありません。";
        asks.track(
            "p",
            &[json!({"text": "どうしますか", "detail": detail})],
            100,
        );
        let tracked = asks.track(
            "p",
            &[json!({"text": "トークン更新の方針", "detail": format!("{detail}\n追記")})],
            200,
        );
        assert_eq!(keys(&tracked.on_board), ["どうしますか"]);
    }

    #[test]
    fn questions_taken_off_the_board_are_kept_until_they_expire_or_come_back() {
        let asks = Asks::open(None);
        asks.track("p", &[ask("Q1 はどうする"), ask("Q2 の名前")], 100);
        // The agent clears its board while it works.
        let cleared = asks.track("p", &[], 200);
        assert!(cleared.on_board.is_empty());
        assert_eq!(keys(&cleared.left).len(), 2);
        assert_eq!(cleared.keys().len(), 2);

        let back = asks.track("p", &[ask("Q2 の名前")], 300);
        assert_eq!(keys(&back.on_board), ["Q2 の名前"]);
        assert_eq!(keys(&back.left), ["Q1 はどうする"]);
        // Other panes are tracked on their own.
        assert!(asks.track("other", &[], 300).left.is_empty());

        let later = asks.track("p", &[ask("Q2 の名前")], 200 + KEEP_LEFT_SECS + 1);
        assert!(later.left.is_empty());
    }

    #[test]
    fn an_answered_question_asked_again_starts_afresh() {
        let asks = Asks::open(None);
        asks.track("p", &[ask("本番に出してよいですか")], 100);
        asks.answered("p", "本番に出してよいですか");
        // Still on the board until the agent reads the answer.
        let waiting = asks.track("p", &[ask("本番に出してよいですか")], 150);
        assert_eq!(keys(&waiting.on_board), ["本番に出してよいですか"]);

        let gone = asks.track("p", &[], 200);
        assert!(gone.left.is_empty(), "answered questions are not kept");
        let again = asks.track("p", &[ask("本番に出してよいですか")], 300);
        assert_eq!(keys(&again.on_board), ["本番に出してよいですか #2"]);
        // Nor does a reworded one take over the answered question's key.
        let fresh = Asks::open(None);
        fresh.track("p", &[ask("本番に出してよいですか")], 100);
        fresh.answered("p", "本番に出してよいですか");
        let reworded = fresh.track("p", &[ask("本番に出してよいですか？")], 200);
        assert_eq!(keys(&reworded.on_board), ["本番に出してよいですか？"]);
    }

    #[test]
    fn questions_are_kept_across_a_restart() {
        let path =
            std::env::temp_dir().join(format!("herdr-sheet-asks-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Asks::open(Some(path.clone())).track("p", &[ask("元の質問の文言")], 100);
        let reopened = Asks::open(Some(path.clone()));
        let tracked = reopened.track("p", &[ask("元の質問の文言を直した")], 200);
        assert_eq!(keys(&tracked.on_board), ["元の質問の文言"]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unrelated_questions_are_not_alike() {
        assert!(likeness(&ask("認証方式はどれにしますか"), &ask("デプロイ先はどこ")).is_none());
        assert!(dice("abc", "ABC") > 0.99);
        assert_eq!(dice("", ""), 0.0);
    }
}
