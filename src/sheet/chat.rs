//! fork: side conversations on the question sheet.
//!
//! Asking the agent "what did you mean by this option?" in its pane puts the
//! exchange into the session's context for good. A question on the sheet
//! therefore has a chat: the first message forks the pane's session
//! (`claude -p --resume <session> --fork-session`), so the copy knows
//! everything the agent knew when it asked, and later messages resume the
//! copy. The original session's record is never written to. The copy may read
//! and search but not change anything, and it is deleted when its question is
//! answered, leaves the board, or the user discards the chat.
//!
//! Chats are kept in a file beside the sheet's endpoint so that a restart or
//! a live handoff neither loses a conversation nor leaves copies behind that
//! nothing would delete.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::warn;

const STATE_FILE: &str = "sheet-chats.json";
const MAX_MESSAGE_CHARS: usize = 8000;
const MAX_ERROR_CHARS: usize = 600;
/// What the copy may do without anyone to ask: look, never touch.
const ALLOWED_TOOLS: &str = "Read Grep Glob WebSearch WebFetch";
const DENIED_TOOLS: &str =
    "Edit Write NotebookEdit mcp__herdr__set_status mcp__herdr__update_board";
/// Variables that would make the copy report itself as the pane's agent, or
/// as a child of whichever agent started the server.
const HIDDEN_ENV: &[&str] = &[
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_SOCKET_PATH",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_JOB_DIR",
    "CLAUDE_PID",
];

/// The session a pane's agent is running, as `pane.get` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Origin {
    session: String,
    pane_cwd: String,
}

impl Origin {
    /// `None` when the pane has no session a chat could be forked from: only
    /// Claude Code sessions Herdr knows the id of, for now.
    pub(super) fn of(pane: &Value) -> Option<Self> {
        let session = pane.get("agent_session")?;
        let id = session.get("value")?.as_str()?;
        let known = session.get("agent").and_then(Value::as_str) == Some("claude")
            && session.get("kind").and_then(Value::as_str) == Some("id")
            && is_session_id(id);
        known.then(|| Self {
            session: id.to_string(),
            pane_cwd: pane
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
    }
}

fn is_session_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(at, ch)| match at {
            8 | 13 | 18 | 23 => ch == '-',
            _ => ch.is_ascii_hexdigit(),
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Message {
    role: String,
    text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Chat {
    pane_id: String,
    ask: String,
    origin: String,
    /// The copy's session id, once Claude Code has reported it.
    #[serde(default)]
    fork: Option<String>,
    #[serde(default)]
    messages: Vec<Message>,
    #[serde(default)]
    error: Option<String>,
    #[serde(skip)]
    turn: Option<Turn>,
}

/// A reply being written.
#[derive(Debug, Clone)]
struct Turn {
    id: u64,
    partial: String,
    activity: String,
    stopped: bool,
    child: Arc<Mutex<Option<Child>>>,
}

#[derive(Default)]
struct State {
    chats: Vec<Chat>,
    next_turn: u64,
}

struct Inner {
    path: PathBuf,
    claude: PathBuf,
    claude_home: PathBuf,
    state: Mutex<State>,
}

#[derive(Clone)]
pub(super) struct Chats(Arc<Inner>);

/// The server's chats, read from disk on first use.
pub(super) fn global() -> &'static Chats {
    static CHATS: OnceLock<Chats> = OnceLock::new();
    CHATS.get_or_init(|| {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let claude_home = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        Chats::open(
            crate::session::data_dir().join(STATE_FILE),
            claude_binary(&home),
            claude_home,
        )
    })
}

/// The server may have been started from a shell whose `PATH` lacks the
/// installer's directory, so fall back to where Claude Code installs itself.
fn claude_binary(home: &Path) -> PathBuf {
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("claude").is_file()));
    let installed = home.join(".local/bin/claude");
    if !on_path && installed.is_file() {
        installed
    } else {
        PathBuf::from("claude")
    }
}

impl Chats {
    pub(super) fn open(path: PathBuf, claude: PathBuf, claude_home: PathBuf) -> Self {
        let chats = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<Chat>>(&bytes).ok())
            .unwrap_or_default();
        let chats = chats
            .into_iter()
            .map(|mut chat| {
                // A reply that was being written when the server stopped is lost.
                let unanswered = chat.messages.last().is_some_and(|last| last.role == "user");
                if unanswered && chat.error.is_none() {
                    chat.error = Some(
                        "herdr が再起動したため、返事を受け取れませんでした。もう一度送ってください。"
                            .into(),
                    );
                }
                chat
            })
            .collect();
        Self(Arc::new(Inner {
            path,
            claude,
            claude_home,
            state: Mutex::new(State {
                chats,
                next_turn: 1,
            }),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save(&self, state: &State) {
        let result = (|| {
            if let Some(dir) = self.0.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let temporary = self.0.path.with_extension("json.tmp");
            let mut file = super::create_private(&temporary)?;
            file.write_all(&serde_json::to_vec(&state.chats).map_err(std::io::Error::other)?)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &self.0.path)
        })();
        if let Err(err) = result {
            warn!(path = %self.0.path.display(), err = %err, "could not save the question sheet chats");
        }
    }

    /// The questions of a pane that have a chat.
    pub(super) fn asks_with_chats(&self, pane_id: &str) -> Vec<String> {
        self.state()
            .chats
            .iter()
            .filter(|chat| chat.pane_id == pane_id)
            .map(|chat| chat.ask.clone())
            .collect()
    }

    pub(super) fn view(&self, pane_id: &str, ask: &str) -> Value {
        let state = self.state();
        let chat = state
            .chats
            .iter()
            .find(|chat| chat.pane_id == pane_id && chat.ask == ask);
        let turn = chat.and_then(|chat| chat.turn.as_ref());
        json!({
            "messages": chat.map(|chat| chat.messages.as_slice()).unwrap_or_default(),
            "running": turn.is_some(),
            "partial": turn.map(|turn| turn.partial.as_str()).unwrap_or_default(),
            "activity": turn.map(|turn| turn.activity.as_str()).unwrap_or_default(),
            "error": chat.and_then(|chat| chat.error.as_deref()),
        })
    }

    /// Adds the user's message and starts the reply.
    pub(super) fn send(
        &self,
        pane_id: &str,
        ask: &str,
        text: &str,
        origin: &Origin,
    ) -> Result<(), String> {
        let text = text
            .trim()
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .take(MAX_MESSAGE_CHARS)
            .collect::<String>();
        if text.is_empty() {
            return Err("メッセージが空です。".into());
        }
        let mut state = self.state();
        let turn_id = state.next_turn;
        state.next_turn += 1;
        let at = match state
            .chats
            .iter()
            .position(|chat| chat.pane_id == pane_id && chat.ask == ask)
        {
            Some(at) => at,
            None => {
                state.chats.push(Chat {
                    pane_id: pane_id.to_string(),
                    ask: ask.to_string(),
                    origin: origin.session.clone(),
                    fork: None,
                    messages: Vec::new(),
                    error: None,
                    turn: None,
                });
                state.chats.len() - 1
            }
        };
        let chat = &mut state.chats[at];
        if chat.turn.is_some() {
            return Err(
                "まだ返事を書いています。終わるのを待つか、止めてから送ってください。".into(),
            );
        }
        let job = Job {
            chats: self.clone(),
            pane_id: pane_id.to_string(),
            ask: ask.to_string(),
            turn_id,
            origin: chat.origin.clone(),
            fork: chat.fork.clone(),
            prompt: match chat.fork {
                Some(_) => text.clone(),
                None => first_prompt(ask, &text),
            },
            cwd: self.session_cwd(&chat.origin, &origin.pane_cwd),
            child: Arc::new(Mutex::new(None)),
        };
        chat.messages.push(Message {
            role: "user".into(),
            text,
        });
        chat.error = None;
        chat.turn = Some(Turn {
            id: turn_id,
            partial: String::new(),
            activity: String::new(),
            stopped: false,
            child: job.child.clone(),
        });
        self.save(&state);
        drop(state);

        let (chats, pane, question) = (self.clone(), pane_id.to_string(), ask.to_string());
        if let Err(err) = crate::thread_spawn::spawn_named("herdr-sheet-chat", move || job.run()) {
            chats.finish(
                &pane,
                &question,
                turn_id,
                Err(format!("開始できませんでした: {err}")),
            );
        }
        Ok(())
    }

    /// Stops the reply being written; what arrived so far is kept.
    pub(super) fn stop(&self, pane_id: &str, ask: &str) {
        let mut state = self.state();
        let turn = state
            .chats
            .iter_mut()
            .find(|chat| chat.pane_id == pane_id && chat.ask == ask)
            .and_then(|chat| chat.turn.as_mut());
        if let Some(turn) = turn {
            turn.stopped = true;
            kill(&turn.child);
        }
    }

    /// Discards chats, deleting the sessions they forked.
    fn close_where(&self, mut closes: impl FnMut(&Chat) -> bool) {
        let mut state = self.state();
        let (closed, kept) = std::mem::take(&mut state.chats)
            .into_iter()
            .partition::<Vec<_>, _>(|chat| closes(chat));
        state.chats = kept;
        if closed.is_empty() {
            return;
        }
        self.save(&state);
        drop(state);
        for chat in closed {
            match chat.turn {
                // The reply's thread deletes the copy once Claude Code has
                // exited and stopped writing to it.
                Some(turn) => kill(&turn.child),
                None => self.delete_fork(chat.fork.as_deref(), &chat.origin),
            }
        }
    }

    pub(super) fn close(&self, pane_id: &str, ask: &str) {
        self.close_where(|chat| chat.pane_id == pane_id && chat.ask == ask);
    }

    /// Discards the chats of a pane whose question is no longer on its board.
    pub(super) fn keep_only(&self, pane_id: &str, asks: &[&str]) {
        self.close_where(|chat| chat.pane_id == pane_id && !asks.contains(&chat.ask.as_str()));
    }

    fn update_turn(&self, pane_id: &str, ask: &str, turn_id: u64, change: impl FnOnce(&mut Chat)) {
        let mut state = self.state();
        let chat = state.chats.iter_mut().find(|chat| {
            chat.pane_id == pane_id
                && chat.ask == ask
                && chat.turn.as_ref().is_some_and(|turn| turn.id == turn_id)
        });
        let Some(chat) = chat else {
            return;
        };
        let fork_before = chat.fork.clone();
        change(chat);
        if chat.fork != fork_before {
            self.save(&state);
        }
    }

    /// Records how a reply ended. Returns whether its chat still exists.
    fn finish(
        &self,
        pane_id: &str,
        ask: &str,
        turn_id: u64,
        reply: Result<String, String>,
    ) -> bool {
        let mut state = self.state();
        let chat = state.chats.iter_mut().find(|chat| {
            chat.pane_id == pane_id
                && chat.ask == ask
                && chat.turn.as_ref().is_some_and(|turn| turn.id == turn_id)
        });
        let Some(chat) = chat else {
            return false;
        };
        let turn = chat.turn.take().expect("the turn was just matched");
        let written = turn.partial.trim();
        match reply {
            _ if turn.stopped => {
                let text = match written {
                    "" => "（止めました）".to_string(),
                    written => format!("{written}\n\n（ここで止めました）"),
                };
                chat.messages.push(Message {
                    role: "assistant".into(),
                    text,
                });
            }
            Ok(result) => chat.messages.push(Message {
                role: "assistant".into(),
                text: match written {
                    "" => result,
                    written => written.to_string(),
                },
            }),
            Err(err) => {
                if !written.is_empty() {
                    chat.messages.push(Message {
                        role: "assistant".into(),
                        text: written.to_string(),
                    });
                }
                chat.error = Some(err.chars().take(MAX_ERROR_CHARS).collect());
            }
        }
        self.save(&state);
        true
    }

    /// Where the session was started: Claude Code looks a session up by the
    /// folder it runs in, which need not be where the pane is now.
    fn session_cwd(&self, session: &str, pane_cwd: &str) -> PathBuf {
        let started_in = self
            .session_files(session)
            .into_iter()
            .find_map(|file| {
                let reader = BufReader::new(std::fs::File::open(file).ok()?);
                reader
                    .lines()
                    .take(200)
                    .map_while(Result::ok)
                    .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
                    .find_map(|entry| Some(PathBuf::from(entry.get("cwd")?.as_str()?)))
            })
            .filter(|dir| dir.is_dir());
        started_in.unwrap_or_else(|| PathBuf::from(pane_cwd))
    }

    fn session_files(&self, session: &str) -> Vec<PathBuf> {
        let Ok(projects) = std::fs::read_dir(self.0.claude_home.join("projects")) else {
            return Vec::new();
        };
        projects
            .filter_map(Result::ok)
            .map(|project| project.path().join(format!("{session}.jsonl")))
            .filter(|file| file.is_file())
            .collect()
    }

    fn delete_fork(&self, fork: Option<&str>, origin: &str) {
        let Some(fork) = fork.filter(|fork| is_session_id(fork) && *fork != origin) else {
            return;
        };
        for file in self.session_files(fork) {
            let _ = std::fs::remove_dir_all(file.with_extension(""));
            if let Err(err) = std::fs::remove_file(&file) {
                warn!(path = %file.display(), err = %err, "could not delete a question sheet chat's session");
            }
        }
        let _ = std::fs::remove_dir_all(self.0.claude_home.join("session-env").join(fork));
        let _ = std::fs::remove_dir_all(self.0.claude_home.join("file-history").join(fork));
    }
}

fn kill(child: &Mutex<Option<Child>>) {
    let mut child = child
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(child) = child.as_mut() {
        let _ = child.kill();
    }
}

/// The copy wakes up mid-task with the whole session in mind, so the first
/// message has to say what this conversation is and what it must not do.
fn first_prompt(ask: &str, text: &str) -> String {
    format!(
        "（ここからは、質問シートの相談用に分岐した使い捨ての会話です。元の会話には何も残らず、\
         相談が終わると消えます。）\n\n\
         あなたが質問シートに載せた次の質問について、ユーザーは答える前に聞きたいことがあります。\n\n\
         質問: {ask}\n\n\
         決まり:\n\
         - 聞かれたことに、分かりやすく短めに答える。答えるためにファイルを読む・検索する・調べるのはよい。\n\
         - ファイルの変更、コミットや push、外部への送信、本来の作業の続きはしない。\
         それらが必要だと思ったら、元の会話でやる案として伝えるだけにする。\n\
         - herdr の set_status と update_board は呼ばない。質問シートやボードを書き換えない。\n\
         - ユーザーは回答を質問シートから元の会話へ送る。ここでの話は元の会話に伝わらないので、\
         「了解しました、そう進めます」のように引き受けない。\n\n\
         ユーザーの発言:\n{text}"
    )
}

struct Job {
    chats: Chats,
    pane_id: String,
    ask: String,
    turn_id: u64,
    origin: String,
    fork: Option<String>,
    prompt: String,
    cwd: PathBuf,
    child: Arc<Mutex<Option<Child>>>,
}

impl Job {
    fn run(mut self) {
        let reply = self.converse();
        let kept = self
            .chats
            .finish(&self.pane_id, &self.ask, self.turn_id, reply);
        if !kept {
            self.chats.delete_fork(self.fork.as_deref(), &self.origin);
        }
    }

    fn converse(&mut self) -> Result<String, String> {
        let mut command = Command::new(&self.chats.0.claude);
        command.arg("-p").arg("--resume");
        match &self.fork {
            Some(fork) => command.arg(fork),
            None => command.arg(&self.origin).arg("--fork-session"),
        };
        command
            .args(["--output-format", "stream-json", "--verbose"])
            .arg("--include-partial-messages")
            .args(["--permission-mode", "dontAsk"])
            .args(["--allowedTools", ALLOWED_TOOLS])
            .args(["--disallowedTools", DENIED_TOOLS])
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in HIDDEN_ENV {
            command.env_remove(name);
        }
        let mut child = command
            .spawn()
            .map_err(|err| format!("claude を起動できませんでした: {err}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(child);

        // Claude Code reads the prompt until stdin closes. Its stderr is
        // drained on the side so a chatty run cannot fill the pipe and stall.
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(self.prompt.as_bytes());
        }
        let errors = stderr.and_then(|stderr| {
            crate::thread_spawn::spawn_named("herdr-sheet-chat-err", move || {
                let mut text = String::new();
                let _ = std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut text);
                text
            })
            .ok()
        });

        let mut result = None;
        for line in stdout
            .into_iter()
            .flat_map(|out| BufReader::new(out).lines())
        {
            let Ok(line) = line else { break };
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            self.note_fork(&event);
            match event.get("type").and_then(Value::as_str) {
                Some("stream_event") => self.note_progress(&event["event"]),
                Some("result") => {
                    let text = event
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let failed = event.get("is_error").and_then(Value::as_bool) == Some(true);
                    result = Some(if failed { Err(text) } else { Ok(text) });
                }
                _ => {}
            }
        }

        let child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut child) = child {
            let _ = child.wait();
        }
        let errors = errors
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default();
        match result {
            Some(Ok(text)) => Ok(text),
            Some(Err(text)) if !text.trim().is_empty() => Err(text),
            _ => Err(match errors.trim() {
                "" => "返事を受け取れませんでした。".to_string(),
                errors => errors.to_string(),
            }),
        }
    }

    /// The copy's session id arrives with the first event; it is saved at
    /// once so the copy can be deleted even if the server stops mid-reply.
    fn note_fork(&mut self, event: &Value) {
        if self.fork.is_some() {
            return;
        }
        let Some(id) = event.get("session_id").and_then(Value::as_str) else {
            return;
        };
        if !is_session_id(id) || id == self.origin {
            return;
        }
        self.fork = Some(id.to_string());
        let fork = self.fork.clone();
        self.chats
            .update_turn(&self.pane_id, &self.ask, self.turn_id, |chat| {
                chat.fork = fork;
            });
    }

    fn note_progress(&self, event: &Value) {
        let kind = event.get("type").and_then(Value::as_str);
        let block = &event["content_block"];
        let delta = &event["delta"];
        self.chats
            .update_turn(&self.pane_id, &self.ask, self.turn_id, |chat| {
                let Some(turn) = chat.turn.as_mut() else {
                    return;
                };
                match kind {
                    Some("content_block_start") => match block["type"].as_str() {
                        Some("tool_use") => {
                            turn.activity = block["name"].as_str().unwrap_or_default().to_string();
                        }
                        Some("text") => {
                            turn.activity.clear();
                            if !turn.partial.is_empty() && !turn.partial.ends_with("\n\n") {
                                turn.partial.push_str("\n\n");
                            }
                        }
                        _ => {}
                    },
                    Some("content_block_delta") if delta["type"] == "text_delta" => {
                        turn.partial
                            .push_str(delta["text"].as_str().unwrap_or_default());
                    }
                    _ => {}
                }
            });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    const ORIGIN: &str = "11111111-1111-4111-8111-111111111111";
    const FORK: &str = "22222222-2222-4222-8222-222222222222";

    struct Sandbox {
        dir: PathBuf,
    }

    impl Sandbox {
        /// A folder with a session to fork and a stand-in for `claude` that
        /// records how it was called and answers from `script`.
        fn new(name: &str, script: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("herdr-sheet-chat-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let project = dir.join("claude/projects/-repo");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::create_dir_all(dir.join("repo")).unwrap();
            let repo = dir.join("repo").display().to_string();
            std::fs::write(
                project.join(format!("{ORIGIN}.jsonl")),
                format!("{{\"type\":\"summary\"}}\n{{\"type\":\"user\",\"cwd\":\"{repo}\"}}\n"),
            )
            .unwrap();
            let bin = dir.join("claude.sh");
            std::fs::write(
                &bin,
                format!(
                    "#!/bin/sh\nD='{}'\necho \"$@\" >> \"$D/args\"\npwd >> \"$D/cwd\"\n\
                     cat >> \"$D/prompts\"\necho >> \"$D/prompts\"\n\
                     touch \"$D/claude/projects/-repo/{FORK}.jsonl\"\n{script}\n",
                    dir.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }

        fn chats(&self) -> Chats {
            Chats::open(
                self.dir.join("chats.json"),
                self.dir.join("claude.sh"),
                self.dir.join("claude"),
            )
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.join(name)).unwrap_or_default()
        }

        fn fork_file(&self) -> PathBuf {
            self.dir.join(format!("claude/projects/-repo/{FORK}.jsonl"))
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn origin() -> Origin {
        Origin {
            session: ORIGIN.into(),
            pane_cwd: "/elsewhere".into(),
        }
    }

    fn wait_until(chats: &Chats, done: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let view = chats.view("w1:p2", "Q1");
            if done(&view) {
                return view;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "timed out: {view}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn idle(view: &Value) -> bool {
        view["running"] == false
    }

    const REPLY: &str = r#"
echo '{"type":"system","subtype":"init","session_id":"22222222-2222-4222-8222-222222222222"}'
echo '{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"案Aは"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","name":"Read"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"速いです。"}}}'
echo '{"type":"result","is_error":false,"result":"速いです。"}'
"#;

    #[test]
    fn only_claude_sessions_with_a_known_id_can_be_forked() {
        let pane = |session: Value| json!({"cwd": "/repo", "agent_session": session});
        assert_eq!(
            Origin::of(&pane(
                json!({"agent": "claude", "kind": "id", "value": ORIGIN})
            )),
            Some(Origin {
                session: ORIGIN.into(),
                pane_cwd: "/repo".into()
            })
        );
        for session in [
            json!({"agent": "codex", "kind": "id", "value": ORIGIN}),
            json!({"agent": "claude", "kind": "id", "value": "--help"}),
            json!({"agent": "claude", "kind": "path", "value": ORIGIN}),
            Value::Null,
        ] {
            assert_eq!(Origin::of(&pane(session.clone())), None, "{session}");
        }
    }

    #[test]
    fn the_first_message_forks_the_session_and_later_ones_resume_the_copy() {
        let sandbox = Sandbox::new("fork", REPLY);
        let chats = sandbox.chats();
        chats
            .send("w1:p2", "Q1", "案Aの弱点は？", &origin())
            .unwrap();
        let view = wait_until(&chats, idle);
        assert_eq!(
            view["messages"],
            json!([
                {"role": "user", "text": "案Aの弱点は？"},
                {"role": "assistant", "text": "案Aは\n\n速いです。"},
            ])
        );
        assert_eq!(view["error"], Value::Null);
        assert_eq!(chats.asks_with_chats("w1:p2"), ["Q1"]);

        chats.send("w1:p2", "Q1", "案Bは？", &origin()).unwrap();
        wait_until(&chats, |view| {
            idle(view) && view["messages"].as_array().unwrap().len() == 4
        });

        let args = sandbox.read("args");
        let calls = args.lines().collect::<Vec<_>>();
        assert!(
            calls[0].starts_with(&format!("-p --resume {ORIGIN} --fork-session ")),
            "{args}"
        );
        assert!(
            calls[1].starts_with(&format!("-p --resume {FORK} --output-format")),
            "{args}"
        );
        assert!(calls[0].contains("--permission-mode dontAsk"), "{args}");
        assert!(calls[0].contains("--disallowedTools Edit Write"), "{args}");
        // The session is looked up from the folder it was started in.
        let repo = sandbox.dir.join("repo").canonicalize().unwrap();
        assert_eq!(
            PathBuf::from(sandbox.read("cwd").lines().next().unwrap())
                .canonicalize()
                .unwrap(),
            repo
        );
        // Only the first message explains the side conversation.
        let prompts = sandbox.read("prompts");
        assert_eq!(prompts.matches("質問: Q1").count(), 1, "{prompts}");
        assert!(
            prompts.contains("ユーザーの発言:\n案Aの弱点は？"),
            "{prompts}"
        );
        assert!(prompts.trim_end().ends_with("案Bは？"), "{prompts}");
    }

    #[test]
    fn chats_survive_a_restart_and_closing_one_deletes_its_copy_only() {
        let sandbox = Sandbox::new("close", REPLY);
        let chats = sandbox.chats();
        chats.send("w1:p2", "Q1", "教えて", &origin()).unwrap();
        wait_until(&chats, idle);
        assert!(sandbox.fork_file().is_file());

        let reopened = sandbox.chats();
        assert_eq!(
            reopened.view("w1:p2", "Q1")["messages"][1]["text"],
            "案Aは\n\n速いです。"
        );

        // A question still on the board keeps its chat.
        reopened.keep_only("w1:p2", &["Q1", "Q2"]);
        reopened.keep_only("w1:other", &[]);
        assert!(sandbox.fork_file().is_file());
        reopened.keep_only("w1:p2", &["Q2"]);
        assert!(!sandbox.fork_file().exists());
        assert!(sandbox
            .dir
            .join(format!("claude/projects/-repo/{ORIGIN}.jsonl"))
            .is_file());
        assert_eq!(reopened.view("w1:p2", "Q1")["messages"], json!([]));
        assert!(sandbox.chats().asks_with_chats("w1:p2").is_empty());
    }

    #[test]
    fn a_failed_reply_is_shown_and_the_chat_can_be_tried_again() {
        let sandbox = Sandbox::new("fail", "echo 'No conversation found' >&2\nexit 1");
        let chats = sandbox.chats();
        chats.send("w1:p2", "Q1", "教えて", &origin()).unwrap();
        let view = wait_until(&chats, idle);
        assert_eq!(view["error"], "No conversation found");
        assert_eq!(view["messages"].as_array().unwrap().len(), 1);
        assert!(chats.send("w1:p2", "Q1", "  ", &origin()).is_err());
        chats.send("w1:p2", "Q1", "もう一度", &origin()).unwrap();
        assert_eq!(chats.view("w1:p2", "Q1")["error"], Value::Null);
        wait_until(&chats, idle);
    }

    #[test]
    fn a_reply_can_be_stopped_and_a_chat_closed_mid_reply_leaves_no_copy() {
        let slow = r#"
echo '{"type":"system","subtype":"init","session_id":"22222222-2222-4222-8222-222222222222"}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"途中まで"}}}'
exec sleep 30
"#;
        let sandbox = Sandbox::new("stop", slow);
        let chats = sandbox.chats();
        chats.send("w1:p2", "Q1", "教えて", &origin()).unwrap();
        wait_until(&chats, |view| view["partial"] == "途中まで");
        assert!(chats.send("w1:p2", "Q1", "まだ？", &origin()).is_err());
        chats.stop("w1:p2", "Q1");
        let view = wait_until(&chats, idle);
        assert_eq!(
            view["messages"][1]["text"],
            "途中まで\n\n（ここで止めました）"
        );

        chats.send("w1:p2", "Q1", "続けて", &origin()).unwrap();
        wait_until(&chats, |view| view["partial"] == "途中まで");
        chats.close("w1:p2", "Q1");
        let start = Instant::now();
        while sandbox.fork_file().exists() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "the copy was not deleted"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
