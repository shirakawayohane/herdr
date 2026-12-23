//! fork: side conversations on the question sheet.
//!
//! Asking the agent "what did you mean by this option?" in its pane puts the
//! exchange into the session's context for good. A question on the sheet
//! therefore has a chat: the first message forks the pane's session, so the
//! copy knows everything the agent knew when it asked, and later messages
//! resume the copy. The original session's record is never written to. The
//! copy may read and search but not change anything, and it is deleted when
//! its question is answered, has been off the board for a day (`super::asks`),
//! or the user discards the chat. A chat belongs to its question's key, so
//! it survives the agent rewording the question.
//!
//! Each agent forks its own way: Claude Code with `claude -p --resume <session>
//! --fork-session`, Codex with `codex exec fork`, and Antigravity, whose
//! command line cannot fork, through `session/fork` of its ACP server.
//!
//! Chats are kept in a file beside the sheet's endpoint so that a restart or
//! a live handoff neither loses a conversation nor leaves copies behind that
//! nothing would delete.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::warn;

const STATE_FILE: &str = "sheet-chats.json";
const MAX_MESSAGE_CHARS: usize = 8000;
const MAX_ERROR_CHARS: usize = 600;
/// What the copy may do without anyone to ask: look, never touch.
const CLAUDE_ALLOWED_TOOLS: &str = "Read Grep Glob WebSearch WebFetch";
const CLAUDE_DENIED_TOOLS: &str =
    "Edit Write NotebookEdit mcp__herdr__set_status mcp__herdr__update_board";
/// Antigravity reads files with its own tools; commands, writes and MCP tools
/// (the board among them) are refused, whatever the user's settings allow.
const AGY_SETTINGS: &str =
    r#"{"permissions":{"deny":["command(*)","write_file(*)","mcp(*)"],"allow":["read_file(*)"]}}"#;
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
    "CODEX_THREAD_ID",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
];

/// The agents whose sessions a chat can fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Agent {
    #[default]
    Claude,
    Codex,
    Agy,
}

impl Agent {
    fn named(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }
}

/// The session a pane's agent is running, as `pane.get` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Origin {
    agent: Agent,
    session: String,
    pane_cwd: String,
}

impl Origin {
    /// `None` when the pane has no session a chat could be forked from: one
    /// of the agents above, whose session id Herdr knows.
    pub(super) fn of(pane: &Value) -> Option<Self> {
        let session = pane.get("agent_session")?;
        let id = session.get("value")?.as_str()?;
        let agent = Agent::named(session.get("agent")?.as_str()?)?;
        let known = session.get("kind").and_then(Value::as_str) == Some("id") && is_session_id(id);
        known.then(|| Self {
            agent,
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

/// Where each agent's command and records are on this machine.
#[derive(Debug, Clone)]
pub(super) struct Tools {
    pub(super) claude: PathBuf,
    pub(super) claude_home: PathBuf,
    pub(super) codex: PathBuf,
    pub(super) codex_home: PathBuf,
    pub(super) agy: PathBuf,
    pub(super) agy_home: PathBuf,
}

impl Tools {
    fn installed() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let dir = |variable: &str, default: PathBuf| {
            std::env::var_os(variable)
                .map(PathBuf::from)
                .unwrap_or(default)
        };
        Self {
            claude: binary("claude", &[home.join(".local/bin/claude")]),
            claude_home: dir("CLAUDE_CONFIG_DIR", home.join(".claude")),
            codex: binary(
                "codex",
                &[
                    PathBuf::from("/opt/homebrew/bin/codex"),
                    PathBuf::from("/usr/local/bin/codex"),
                ],
            ),
            codex_home: dir("CODEX_HOME", home.join(".codex")),
            agy: binary("agy", &[home.join(".local/bin/agy")]),
            agy_home: home.join(".gemini/antigravity-cli"),
        }
    }

    fn binary(&self, agent: Agent) -> &Path {
        match agent {
            Agent::Claude => &self.claude,
            Agent::Codex => &self.codex,
            Agent::Agy => &self.agy,
        }
    }
}

/// The server may have been started from a shell whose `PATH` lacks the
/// installer's directory, so fall back to where the agent installs itself.
fn binary(name: &str, installed: &[PathBuf]) -> PathBuf {
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()));
    installed
        .iter()
        .find(|path| !on_path && path.is_file())
        .cloned()
        .unwrap_or_else(|| PathBuf::from(name))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Message {
    role: String,
    text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Chat {
    pane_id: String,
    /// The question's key (`super::asks`): the text it had when first seen.
    ask: String,
    #[serde(default)]
    agent: Agent,
    origin: String,
    /// The copy's session id, once the agent has reported it.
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
    tools: Tools,
    state: Mutex<State>,
}

#[derive(Clone)]
pub(super) struct Chats(Arc<Inner>);

/// The server's chats, read from disk on first use.
pub(super) fn global() -> &'static Chats {
    static CHATS: OnceLock<Chats> = OnceLock::new();
    CHATS.get_or_init(|| {
        Chats::open(
            crate::session::data_dir().join(STATE_FILE),
            Tools::installed(),
        )
    })
}

impl Chats {
    pub(super) fn open(path: PathBuf, tools: Tools) -> Self {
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
            tools,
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

    /// The session of a Claude Code background job a pane shows: through
    /// `claude attach <job>`, or an interactive session parked on a job in
    /// agent view. Claude keeps each job's session in `jobs/<job>/state.json`.
    pub(super) fn claude_background_session(&self, processes: &[Value]) -> Option<String> {
        let home = &self.0.tools.claude_home;
        let read = |path: PathBuf| -> Option<Value> {
            serde_json::from_slice(&std::fs::read(path).ok()?).ok()
        };
        processes.iter().find_map(|process| {
            let argv = process
                .get("argv")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            let program = argv.first()?;
            if program.rsplit('/').next() != Some("claude") {
                return None;
            }
            let job = match argv.iter().position(|arg| *arg == "attach") {
                Some(at) => argv[at + 1..]
                    .iter()
                    .find(|arg| !arg.starts_with('-'))?
                    .to_string(),
                None => {
                    let pid = process.get("pid")?.as_u64()?;
                    let session = read(home.join("sessions").join(format!("{pid}.json")))?;
                    session.get("parkedJobId")?.as_str()?.to_string()
                }
            };
            if is_session_id(&job) {
                return Some(job);
            }
            let plain = !job.is_empty()
                && job
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');
            if !plain {
                return None;
            }
            let state = read(home.join("jobs").join(&job).join("state.json"))?;
            let id = state.get("sessionId")?.as_str()?;
            is_session_id(id).then(|| id.to_string())
        })
    }

    /// The Codex session a pane shows. `reported` is the session Herdr was
    /// told about, which stays on the parent after `/fork`, and is another
    /// pane's session when a background Codex server's hook reported it.
    /// In order:
    /// - a session id in the title (`thread-id` in Codex's `/title`);
    /// - the conversation the pane's Codex last wrote to among those it has
    ///   open (`open_files`): Codex running in the pane keeps a fork and its
    ///   parent open, while one attached to a background server opens none;
    /// - the session whose name and folder the title shows ("thread name |
    ///   project"), the one written to last if a fork shares the name;
    /// - the reported session, unless the title should have named it.
    pub(super) fn codex_session(
        &self,
        title: &str,
        reported: Option<&str>,
        open_files: impl FnOnce() -> Vec<PathBuf>,
    ) -> Option<String> {
        let parts = title
            .split(" | ")
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        if let Some(id) = parts
            .iter()
            .find(|part| is_session_id(part) && self.codex_session_file(part).is_some())
        {
            return Some(id.to_string());
        }
        let sessions = self.0.tools.codex_home.join("sessions");
        let opened = open_files()
            .into_iter()
            .filter(|file| file.starts_with(&sessions))
            .filter_map(|file| {
                let name = file.file_name()?.to_str()?;
                let id = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
                let id = id.get(id.len().checked_sub(36)?..)?.to_string();
                // A subagent's conversation is not the one on screen.
                let source =
                    first_value(&file, 1, |entry| entry.get("payload")?.get("thread_source"));
                (is_session_id(&id) && source.as_deref() != Some("subagent")).then_some((id, file))
            })
            .collect::<Vec<_>>();
        if let Some(id) = last_written(&opened) {
            return Some(id);
        }
        let index = std::fs::read_to_string(self.0.tools.codex_home.join("session_index.jsonl"))
            .unwrap_or_default();
        // Renaming appends a line, so a session's last line has its name.
        let mut names = std::collections::HashMap::new();
        for entry in index
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            if let (Some(id), Some(name)) = (entry["id"].as_str(), entry["thread_name"].as_str()) {
                names.insert(id.to_string(), name.trim().to_string());
            }
        }
        let named = names
            .iter()
            .filter(|(id, name)| is_session_id(id) && parts.contains(&name.as_str()))
            .filter_map(|(id, _)| Some((id.clone(), self.codex_session_file(id)?)))
            .filter(|(_, file)| {
                let cwd = first_value(file, 1, |entry| entry.get("payload")?.get("cwd"))
                    .unwrap_or_default();
                Path::new(&cwd)
                    .components()
                    .filter_map(|part| part.as_os_str().to_str())
                    .any(|folder| parts.contains(&folder))
            })
            .collect::<Vec<_>>();
        last_written(&named).or_else(|| {
            // The title names no session: nothing to check the report with.
            reported
                .filter(|id| is_session_id(id) && (!names.contains_key(*id) || parts.is_empty()))
                .map(str::to_string)
        })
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
    /// `ask` is the question's key; `question` its text now.
    pub(super) fn send(
        &self,
        pane_id: &str,
        ask: &str,
        question: &str,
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
        let prompt = super::images::with_hint(&text);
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
                    agent: origin.agent,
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
            agent: chat.agent,
            origin: chat.origin.clone(),
            fork: chat.fork.clone(),
            said: prompt.clone(),
            prompt: match chat.fork {
                Some(_) => prompt,
                None => first_prompt(question, &prompt),
            },
            cwd: self.session_cwd(chat.agent, &chat.origin, &origin.pane_cwd),
            child: Arc::new(Mutex::new(None)),
            step: None,
            break_pending: false,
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
                // The reply's thread deletes the copy once the agent has
                // exited and stopped writing to it.
                Some(turn) => kill(&turn.child),
                None => self.delete_fork_later(chat.agent, chat.fork, chat.origin),
            }
        }
    }

    pub(super) fn close(&self, pane_id: &str, ask: &str) {
        self.close_where(|chat| chat.pane_id == pane_id && chat.ask == ask);
    }

    /// Discards the chats of a pane whose question the sheet no longer keeps.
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

    /// Whether the reply was stopped, or its chat discarded.
    fn abandoned(&self, pane_id: &str, ask: &str, turn_id: u64) -> bool {
        let state = self.state();
        !state.chats.iter().any(|chat| {
            chat.pane_id == pane_id
                && chat.ask == ask
                && chat
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.id == turn_id && !turn.stopped)
        })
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
                    "" => result.trim().to_string(),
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
    /// folder it runs in, and Codex runs its commands where the session
    /// began; neither need be where the pane is now. Antigravity keeps no
    /// such record, so it runs where the pane is.
    fn session_cwd(&self, agent: Agent, session: &str, pane_cwd: &str) -> PathBuf {
        let started_in = match agent {
            Agent::Claude => self
                .claude_session_files(session)
                .into_iter()
                .find_map(|file| first_value(&file, 200, |entry| entry.get("cwd"))),
            Agent::Codex => self
                .codex_session_file(session)
                .and_then(|file| first_value(&file, 1, |entry| entry.get("payload")?.get("cwd"))),
            Agent::Agy => None,
        };
        // A folder that is gone would keep the agent from starting at all.
        [started_in.map(PathBuf::from), Some(PathBuf::from(pane_cwd))]
            .into_iter()
            .flatten()
            .chain(std::env::var_os("HOME").map(PathBuf::from))
            .find(|dir| dir.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    fn claude_session_files(&self, session: &str) -> Vec<PathBuf> {
        let Ok(projects) = std::fs::read_dir(self.0.tools.claude_home.join("projects")) else {
            return Vec::new();
        };
        projects
            .filter_map(Result::ok)
            .map(|project| project.path().join(format!("{session}.jsonl")))
            .filter(|file| file.is_file())
            .collect()
    }

    /// Codex files a session as `sessions/<year>/<month>/<day>/rollout-<time>-<id>.jsonl`.
    fn codex_session_file(&self, session: &str) -> Option<PathBuf> {
        let suffix = format!("-{session}.jsonl");
        let mut folders = vec![(self.0.tools.codex_home.join("sessions"), 0)];
        while let Some((folder, depth)) = folders.pop() {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if depth < 3 && path.is_dir() {
                    folders.push((path, depth + 1));
                } else if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(&suffix))
                {
                    return Some(path);
                }
            }
        }
        None
    }

    /// Deletes a copy without holding up the caller: Codex and Antigravity
    /// delete their sessions through their own commands.
    fn delete_fork_later(&self, agent: Agent, fork: Option<String>, origin: String) {
        let chats = self.clone();
        let work = move || chats.delete_fork(agent, fork.as_deref(), &origin);
        if agent == Agent::Claude {
            work();
        } else if let Err(err) = crate::thread_spawn::spawn_named("herdr-sheet-chat-delete", work) {
            warn!(err = %err, "could not start deleting a question sheet chat's session");
        }
    }

    fn delete_fork(&self, agent: Agent, fork: Option<&str>, origin: &str) {
        let Some(fork) = fork.filter(|fork| is_session_id(fork) && *fork != origin) else {
            return;
        };
        let tools = &self.0.tools;
        match agent {
            Agent::Claude => {
                for file in self.claude_session_files(fork) {
                    let _ = std::fs::remove_dir_all(file.with_extension(""));
                    if let Err(err) = std::fs::remove_file(&file) {
                        warn!(path = %file.display(), err = %err, "could not delete a question sheet chat's session");
                    }
                }
                let _ = std::fs::remove_dir_all(tools.claude_home.join("session-env").join(fork));
                let _ = std::fs::remove_dir_all(tools.claude_home.join("file-history").join(fork));
            }
            Agent::Codex => {
                run_quietly(agent_command(&tools.codex).args(["delete", "--force", fork]))
            }
            Agent::Agy => {
                run_quietly(agent_command(&tools.agy).args([
                    "conversations",
                    "clean",
                    "--yes",
                    fork,
                ]));
                // The command leaves the conversation's folder of notes behind.
                let _ = std::fs::remove_dir_all(tools.agy_home.join("brain").join(fork));
            }
        }
    }
}

/// The first value `pick` finds in the first `lines` lines of a JSONL file.
fn first_value(
    file: &Path,
    lines: usize,
    pick: impl Fn(&Value) -> Option<&Value>,
) -> Option<String> {
    let reader = BufReader::new(std::fs::File::open(file).ok()?);
    reader
        .lines()
        .take(lines)
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .find_map(|entry| Some(pick(&entry)?.as_str()?.to_string()))
}

/// The session whose file was written to last; the newer one on a tie,
/// since Codex's ids begin with their creation time.
fn last_written(sessions: &[(String, PathBuf)]) -> Option<String> {
    sessions
        .iter()
        .max_by_key(|(id, file)| {
            let written = std::fs::metadata(file)
                .and_then(|meta| meta.modified())
                .ok();
            (written, id.clone())
        })
        .map(|(id, _)| id.clone())
}

/// A command for an agent, without the variables that would tie it to a pane.
fn agent_command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    for name in HIDDEN_ENV {
        command.env_remove(name);
    }
    command
}

fn run_quietly(command: &mut Command) {
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => warn!(?command, %status, "could not delete a question sheet chat's session"),
        Err(err) => warn!(?command, err = %err, "could not delete a question sheet chat's session"),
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
/// The lines around a proposed answer in a reply, which the sheet shows with
/// buttons to send it as the answer (`page.html`'s `splitProposal`).
const PROPOSAL_OPEN: &str = "<回答案>";
const PROPOSAL_CLOSE: &str = "</回答案>";

/// A reply that answers nothing.
fn says_nothing(reply: &str) -> bool {
    let reply = reply.trim().trim_end_matches('.').trim();
    reply.is_empty() || reply.eq_ignore_ascii_case("no response requested")
}

fn ask_again(said: &str) -> String {
    format!(
        "（質問シートの相談です。直前のあなたの返事は「No response requested.」だけで、\
         ユーザーには何も届いていません。ユーザーは返事を待っています。次の発言に、\
         相談の決まりに沿って答えてください。）\n\n\
         ユーザーの発言:\n{said}"
    )
}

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
         「了解しました、そう進めます」のように引き受けない。\n\
         - 話が進み、ユーザーの考えがこの質問に答えられるところまで固まったら（案を選んだ、条件を\
         言った、「それでいい」と言ったなど）、返事の最後に回答案を出し、「この内容を回答にしますか？」\
         と聞く。ユーザーに頼まれたときも出す。まだ固まっていないうちは出さない。\
         直してほしいと言われたら、直した回答案を同じ形でもう一度出す。回答案は、次のように\
         {PROPOSAL_OPEN} と {PROPOSAL_CLOSE} の行で挟む（質問シートが送信ボタン付きで表示する）:\n\
         {PROPOSAL_OPEN}\n（元の会話へ送る回答文）\n{PROPOSAL_CLOSE}\n\
         - 回答文は、ユーザーの立場でユーザーの言葉として書く（「〜にします」「〜でお願いします」）。\
         選んだ案・決めたこと・付けた条件を、元の会話のエージェントがそのまま動ける具体さで書き、\
         元の会話が知らないと判断を誤る前提（相談で分かったこと・決めた理由）だけを短く添える。\
         相談で決まらなかったことは決めつけず「未定: 〜」と書く。前置きや相談の要約は書かない。\n\
         - ユーザーが相談に貼った画像は、元の会話に届いていない。回答に要る画像は、\
         「![画像](パス)」の行を回答文にそのまま入れる。\n\n\
         ユーザーの発言:\n{text}"
    )
}

/// A child whose output is read line by line, with its stderr kept aside.
struct Running {
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    errors: Option<std::thread::JoinHandle<String>>,
}

struct Job {
    chats: Chats,
    pane_id: String,
    ask: String,
    turn_id: u64,
    agent: Agent,
    origin: String,
    fork: Option<String>,
    /// What the user wrote, for asking again (`run`).
    said: String,
    prompt: String,
    cwd: PathBuf,
    child: Arc<Mutex<Option<Child>>>,
    /// The Antigravity step whose text is being written, and whether its
    /// text still has to be set apart from the step before.
    step: Option<u64>,
    break_pending: bool,
}

impl Job {
    fn run(mut self) {
        let mut reply = self.converse();
        // fork: Claude now and then meets a real message with only "No
        // response requested.", as if nobody had asked anything. Asking once
        // more in the same copy gets the answer.
        let unanswered = reply.as_deref().is_ok_and(says_nothing);
        if unanswered
            && self.fork.is_some()
            && !self.chats.abandoned(&self.pane_id, &self.ask, self.turn_id)
        {
            self.note_turn(|turn| {
                turn.partial.clear();
                turn.activity.clear();
            });
            self.prompt = ask_again(&self.said);
            reply = self.converse();
        }
        let kept = self
            .chats
            .finish(&self.pane_id, &self.ask, self.turn_id, reply);
        if !kept {
            self.chats
                .delete_fork(self.agent, self.fork.as_deref(), &self.origin);
        }
    }

    fn converse(&mut self) -> Result<String, String> {
        if self.agent == Agent::Agy && self.fork.is_none() {
            self.fork_with_acp()?;
            if self.chats.abandoned(&self.pane_id, &self.ask, self.turn_id) {
                return Err("止めました。".into());
            }
        }
        let tools = &self.chats.0.tools;
        let mut command = agent_command(tools.binary(self.agent));
        match self.agent {
            Agent::Claude => {
                command.arg("-p").arg("--resume");
                match &self.fork {
                    Some(fork) => command.arg(fork),
                    None => command.arg(&self.origin).arg("--fork-session"),
                };
                command
                    .args(["--output-format", "stream-json", "--verbose"])
                    .arg("--include-partial-messages")
                    .args(["--permission-mode", "dontAsk"])
                    .args(["--allowedTools", CLAUDE_ALLOWED_TOOLS])
                    .args(["--disallowedTools", CLAUDE_DENIED_TOOLS]);
            }
            Agent::Codex => {
                // Without a terminal Codex refuses every MCP call and the
                // read-only sandbox every write.
                let (verb, session) = match &self.fork {
                    Some(fork) => ("resume", fork),
                    None => ("fork", &self.origin),
                };
                command
                    .args(["exec", verb, "--json", "--skip-git-repo-check"])
                    .args(["-c", "sandbox_mode=\"read-only\""])
                    .arg(session)
                    .arg("-");
            }
            Agent::Agy => {
                let fork = self.fork.as_deref().unwrap_or_default();
                command
                    .args(["--output-format", "stream-json"])
                    .args(["--conversation", fork])
                    .args(["--settings", AGY_SETTINGS])
                    .arg(format!("--print={}", self.prompt));
            }
        }
        command.current_dir(&self.cwd);
        let mut running = self.start(command)?;
        // Claude Code and Codex read the prompt until stdin closes.
        if let Some(mut stdin) = running.stdin.take() {
            if self.agent != Agent::Agy {
                let _ = stdin.write_all(self.prompt.as_bytes());
            }
        }

        let mut result = None;
        for line in running
            .stdout
            .take()
            .into_iter()
            .flat_map(|out| BufReader::new(out).lines())
        {
            let Ok(line) = line else { break };
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let ended = match self.agent {
                Agent::Claude => self.note_claude(&event),
                Agent::Codex => self.note_codex(&event),
                Agent::Agy => self.note_agy(&event),
            };
            if ended.is_some() {
                result = ended;
            }
        }

        let errors = self.wait(running);
        match result {
            Some(Ok(text)) => Ok(text),
            Some(Err(text)) if !text.trim().is_empty() => Err(text),
            _ => Err(match errors.trim() {
                "" => "返事を受け取れませんでした。".to_string(),
                errors => errors.to_string(),
            }),
        }
    }

    /// Starts the agent. Its stderr is drained on the side so a chatty run
    /// cannot fill the pipe and stall.
    fn start(&self, mut command: Command) -> Result<Running, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("{} を起動できませんでした: {err}", self.agent.command()))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(child);
        let errors = stderr.and_then(|stderr| {
            crate::thread_spawn::spawn_named("herdr-sheet-chat-err", move || {
                let mut text = String::new();
                let _ = std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut text);
                text
            })
            .ok()
        });
        Ok(Running {
            stdin,
            stdout,
            errors,
        })
    }

    /// Waits for the agent to exit and returns what it wrote to stderr.
    fn wait(&self, running: Running) -> String {
        let child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut child) = child {
            let _ = child.wait();
        }
        running
            .errors
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }

    /// Antigravity's command line can resume a conversation but not fork
    /// one, so the copy is made by its ACP server, which then exits.
    fn fork_with_acp(&mut self) -> Result<(), String> {
        let tools = &self.chats.0.tools;
        let mut command = agent_command(&tools.agy);
        command.arg("acp").current_dir(&self.cwd);
        let mut running = self.start(command)?;
        let mut stdin = running
            .stdin
            .take()
            .ok_or("agy acp に書き込めませんでした。")?;
        let mut request = |id: u64, method: &str, params: Value| {
            let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            writeln!(stdin, "{line}")
                .and_then(|()| stdin.flush())
                .map_err(|err| format!("agy acp に書き込めませんでした: {err}"))
        };
        let initialize = json!({"protocolVersion": 1, "clientCapabilities": {}});
        let mut outcome = request(1, "initialize", initialize).and(Err(
            "agy acp から分岐した会話が返ってきませんでした。".to_string(),
        ));
        let lines = running
            .stdout
            .take()
            .into_iter()
            .flat_map(|out| BufReader::new(out).lines())
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
            // Requests and notifications from the server are not answers.
            .filter(|message| message.get("method").is_none());
        for message in lines {
            if let Some(error) = message.get("error") {
                outcome = Err(error["message"]
                    .as_str()
                    .unwrap_or("agy acp がエラーを返しました。")
                    .to_string());
                break;
            }
            match message["id"].as_u64() {
                Some(1) => {
                    let fork = json!({"sessionId": self.origin, "cwd": self.cwd, "mcpServers": []});
                    if let Err(err) = request(2, "session/fork", fork) {
                        outcome = Err(err);
                        break;
                    }
                }
                Some(2) => {
                    outcome = message["result"]["sessionId"]
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| "agy acp が分岐した会話を返しませんでした。".to_string());
                    break;
                }
                _ => {}
            }
        }
        // Closing stdin ends the server; it is killed if it lingers.
        drop(stdin);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let mut child = self
                .child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !matches!(child.as_mut().map(Child::try_wait), Some(Ok(None))) {
                break;
            }
            drop(child);
            std::thread::sleep(Duration::from_millis(50));
        }
        kill(&self.child);
        let errors = self.wait(running);
        let fork = outcome.map_err(|err| match errors.trim() {
            "" => err,
            errors => format!("{err}\n{errors}"),
        })?;
        self.note_fork(&fork);
        match self.fork {
            Some(_) => Ok(()),
            None => Err(format!("agy acp が使えない会話 ID を返しました: {fork}")),
        }
    }

    /// The copy's session id is saved as soon as it is known, so the copy
    /// can be deleted even if the server stops mid-reply.
    fn note_fork(&mut self, id: &str) {
        if self.fork.is_some() || !is_session_id(id) || id == self.origin {
            return;
        }
        self.fork = Some(id.to_string());
        let fork = self.fork.clone();
        self.chats
            .update_turn(&self.pane_id, &self.ask, self.turn_id, |chat| {
                chat.fork = fork;
            });
    }

    fn note_turn(&self, change: impl FnOnce(&mut Turn)) {
        self.chats
            .update_turn(&self.pane_id, &self.ask, self.turn_id, |chat| {
                if let Some(turn) = chat.turn.as_mut() {
                    change(turn);
                }
            });
    }

    /// Claude Code's `stream-json`: the session id comes with every event,
    /// the reply as text deltas.
    fn note_claude(&mut self, event: &Value) -> Option<Result<String, String>> {
        if let Some(id) = event.get("session_id").and_then(Value::as_str) {
            self.note_fork(id);
        }
        match event.get("type").and_then(Value::as_str) {
            Some("stream_event") => {
                let event = &event["event"];
                let block = &event["content_block"];
                let delta = &event["delta"];
                match event["type"].as_str() {
                    Some("content_block_start") => match block["type"].as_str() {
                        Some("tool_use") => self.note_turn(|turn| {
                            turn.activity = block["name"].as_str().unwrap_or_default().to_string();
                        }),
                        Some("text") => self.note_turn(start_paragraph),
                        _ => {}
                    },
                    Some("content_block_delta") if delta["type"] == "text_delta" => {
                        self.note_turn(|turn| {
                            turn.partial
                                .push_str(delta["text"].as_str().unwrap_or_default());
                        });
                    }
                    _ => {}
                }
                None
            }
            Some("result") => {
                let text = event
                    .get("result")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let failed = event.get("is_error").and_then(Value::as_bool) == Some(true);
                Some(if failed { Err(text) } else { Ok(text) })
            }
            _ => None,
        }
    }

    /// `codex exec --json`: the thread id first, then whole items.
    fn note_codex(&mut self, event: &Value) -> Option<Result<String, String>> {
        let item = &event["item"];
        match event.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                if let Some(id) = event["thread_id"].as_str() {
                    self.note_fork(id);
                }
                None
            }
            Some("item.started") => {
                let activity = match item["type"].as_str() {
                    Some("command_execution") => "コマンド".to_string(),
                    Some("web_search") => "WebSearch".to_string(),
                    Some("mcp_tool_call") => item["tool"].as_str().unwrap_or("MCP").to_string(),
                    _ => return None,
                };
                self.note_turn(|turn| turn.activity = activity);
                None
            }
            Some("item.completed") if item["type"] == "agent_message" => {
                let text = item["text"].as_str().unwrap_or_default();
                self.note_turn(|turn| {
                    start_paragraph(turn);
                    turn.partial.push_str(text);
                });
                None
            }
            Some("turn.completed") => Some(Ok(String::new())),
            Some("turn.failed") => Some(Err(event["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_string())),
            Some("error") => Some(Err(event["message"]
                .as_str()
                .unwrap_or_default()
                .to_string())),
            _ => None,
        }
    }

    /// Antigravity's `stream-json`: numbered steps, the reply as text deltas.
    fn note_agy(&mut self, event: &Value) -> Option<Result<String, String>> {
        match event.get("event").and_then(Value::as_str) {
            Some("step_update") => {
                let step = &event["step_update"];
                match step["step_type"].as_str() {
                    Some("agent_response") => {
                        let text = step["text_delta"].as_str().unwrap_or_default();
                        let index = step["step_index"].as_u64();
                        if self.step != index {
                            self.step = index;
                            self.break_pending = true;
                        }
                        // Blank text that opens a step is not worth a paragraph.
                        if text.is_empty() || (self.break_pending && text.trim().is_empty()) {
                            return None;
                        }
                        let new_paragraph = std::mem::take(&mut self.break_pending);
                        self.note_turn(|turn| {
                            if new_paragraph {
                                start_paragraph(turn);
                            }
                            turn.activity.clear();
                            turn.partial.push_str(text);
                        });
                    }
                    Some("tool") if step["state"] == "ACTIVE" => {
                        let name = step["tool_name"].as_str().unwrap_or_default().to_string();
                        self.note_turn(|turn| turn.activity = name);
                    }
                    _ => {}
                }
                None
            }
            Some("result") => {
                let result = &event["result"];
                let text = result["response"].as_str().unwrap_or_default().to_string();
                Some(match result["status"].as_str() {
                    Some("SUCCESS") => Ok(text),
                    status => Err(result["error"]
                        .as_str()
                        .map(str::to_string)
                        .filter(|error| !error.is_empty())
                        .unwrap_or_else(|| match text.trim() {
                            "" => format!("agy が止まりました（{}）", status.unwrap_or("不明")),
                            _ => text,
                        })),
                })
            }
            _ => None,
        }
    }
}

/// Text that follows a tool call starts a new paragraph.
fn start_paragraph(turn: &mut Turn) {
    turn.activity.clear();
    if !turn.partial.is_empty() && !turn.partial.ends_with("\n\n") {
        turn.partial.push_str("\n\n");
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
                Tools {
                    claude: self.dir.join("claude.sh"),
                    claude_home: self.dir.join("claude"),
                    codex: self.dir.join("codex.sh"),
                    codex_home: self.dir.join("codex"),
                    agy: self.dir.join("agy.sh"),
                    agy_home: self.dir.join("agy"),
                },
            )
        }

        /// Adds a stand-in for another agent, which records its calls the
        /// same way, with a session to fork in that agent's records.
        fn with(self, agent: Agent, script: &str) -> Self {
            let repo = self.dir.join("repo").display().to_string();
            match agent {
                Agent::Claude => {}
                Agent::Codex => {
                    let day = self.dir.join("codex/sessions/2026/12/09");
                    std::fs::create_dir_all(&day).unwrap();
                    std::fs::write(
                        day.join(format!("rollout-2026-12-09T10-00-00-{ORIGIN}.jsonl")),
                        format!(
                            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"{repo}\"}}}}\n"
                        ),
                    )
                    .unwrap();
                }
                Agent::Agy => {
                    std::fs::create_dir_all(self.dir.join("agy/conversations")).unwrap();
                    std::fs::create_dir_all(self.dir.join(format!("agy/brain/{FORK}"))).unwrap();
                }
            }
            let bin = self.dir.join(format!("{}.sh", agent.command()));
            std::fs::write(
                &bin,
                format!(
                    "#!/bin/sh\nD='{}'\necho \"$@\" >> \"$D/args\"\npwd >> \"$D/cwd\"\n{script}\n",
                    self.dir.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            self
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
        origin_of(Agent::Claude)
    }

    fn origin_of(agent: Agent) -> Origin {
        Origin {
            agent,
            session: ORIGIN.into(),
            pane_cwd: "/elsewhere".into(),
        }
    }

    fn wait_for_file_to_go(file: &Path) {
        let start = Instant::now();
        while file.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{} was not deleted",
                file.display()
            );
            std::thread::sleep(Duration::from_millis(20));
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
    fn sessions_of_known_agents_with_a_known_id_can_be_forked() {
        let pane = |session: Value| json!({"cwd": "/repo", "agent_session": session});
        for (name, agent) in [
            ("claude", Agent::Claude),
            ("codex", Agent::Codex),
            ("agy", Agent::Agy),
        ] {
            assert_eq!(
                Origin::of(&pane(json!({"agent": name, "kind": "id", "value": ORIGIN}))),
                Some(Origin {
                    agent,
                    session: ORIGIN.into(),
                    pane_cwd: "/repo".into()
                })
            );
        }
        for session in [
            json!({"agent": "opencode", "kind": "id", "value": ORIGIN}),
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
            .send("w1:p2", "Q1", "Q1", "案Aの弱点は？", &origin())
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

        chats
            .send("w1:p2", "Q1", "Q1", "案Bは？", &origin())
            .unwrap();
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
        assert_eq!(
            prompts.matches("この内容を回答にしますか").count(),
            1,
            "{prompts}"
        );
        assert!(
            prompts.contains("ユーザーの発言:\n案Aの弱点は？"),
            "{prompts}"
        );
        assert!(prompts.trim_end().ends_with("案Bは？"), "{prompts}");
    }

    #[test]
    fn a_reply_that_answers_nothing_is_asked_for_again_once() {
        // The first run says nothing; every later one answers.
        let sandbox = Sandbox::new(
            "nothing",
            &format!(
                "if [ -e \"$D/answered\" ]; then\n{REPLY}\nelse\ntouch \"$D/answered\"\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{FORK}\"}}'\n\
                 echo '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\
                 \"delta\":{{\"type\":\"text_delta\",\"text\":\"No response requested.\"}}}}}}'\n\
                 echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"No response requested.\"}}'\n\
                 fi"
            ),
        );
        let chats = sandbox.chats();
        chats
            .send("w1:p2", "Q1", "Q1", "提案を出して", &origin())
            .unwrap();
        let view = wait_until(&chats, idle);
        assert_eq!(
            view["messages"],
            json!([
                {"role": "user", "text": "提案を出して"},
                {"role": "assistant", "text": "案Aは\n\n速いです。"},
            ])
        );
        let args = sandbox.read("args");
        let calls = args.lines().collect::<Vec<_>>();
        assert_eq!(calls.len(), 2, "{args}");
        // Asked again in the copy, quoting what the user wrote.
        assert!(
            calls[1].starts_with(&format!("-p --resume {FORK} ")),
            "{args}"
        );
        let prompts = sandbox.read("prompts");
        assert!(
            prompts.contains("No response requested.」だけ"),
            "{prompts}"
        );
        assert!(prompts.trim_end().ends_with("提案を出して"), "{prompts}");
        assert!(says_nothing(" No response requested. "));
        assert!(says_nothing(""));
        assert!(!says_nothing("いいえ"));
    }

    #[test]
    fn chats_survive_a_restart_and_closing_one_deletes_its_copy_only() {
        let sandbox = Sandbox::new("close", REPLY);
        let chats = sandbox.chats();
        chats
            .send("w1:p2", "Q1", "Q1", "教えて", &origin())
            .unwrap();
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
        chats
            .send("w1:p2", "Q1", "Q1", "教えて", &origin())
            .unwrap();
        let view = wait_until(&chats, idle);
        assert_eq!(view["error"], "No conversation found");
        assert_eq!(view["messages"].as_array().unwrap().len(), 1);
        assert!(chats.send("w1:p2", "Q1", "Q1", "  ", &origin()).is_err());
        chats
            .send("w1:p2", "Q1", "Q1", "もう一度", &origin())
            .unwrap();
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
        chats
            .send("w1:p2", "Q1", "Q1", "教えて", &origin())
            .unwrap();
        wait_until(&chats, |view| view["partial"] == "途中まで");
        assert!(chats
            .send("w1:p2", "Q1", "Q1", "まだ？", &origin())
            .is_err());
        chats.stop("w1:p2", "Q1");
        let view = wait_until(&chats, idle);
        assert_eq!(
            view["messages"][1]["text"],
            "途中まで\n\n（ここで止めました）"
        );

        chats
            .send("w1:p2", "Q1", "Q1", "続けて", &origin())
            .unwrap();
        wait_until(&chats, |view| view["partial"] == "途中まで");
        chats.close("w1:p2", "Q1");
        wait_for_file_to_go(&sandbox.fork_file());
    }

    #[test]
    fn a_pane_attached_to_a_claude_background_job_shows_that_jobs_session() {
        let sandbox = Sandbox::new("bg", "exit 1");
        let chats = sandbox.chats();
        let claude = sandbox.dir.join("claude");
        std::fs::create_dir_all(claude.join("jobs/a2f200c9")).unwrap();
        std::fs::write(
            claude.join("jobs/a2f200c9/state.json"),
            format!(r#"{{"sessionId":"{FORK}","forkParentSessionId":"{ORIGIN}"}}"#),
        )
        .unwrap();
        std::fs::create_dir_all(claude.join("sessions")).unwrap();
        std::fs::write(
            claude.join("sessions/4242.json"),
            r#"{"pid":4242,"parkedJobId":"a2f200c9"}"#,
        )
        .unwrap();
        let process = |pid: u64, argv: &[&str]| json!({"pid": pid, "argv": argv});
        let session = |processes: &[Value]| chats.claude_background_session(processes);

        assert_eq!(
            session(&[
                process(1, &["/bin/zsh"]),
                process(2, &["/Users/me/.local/bin/claude", "attach", "a2f200c9"]),
            ]),
            Some(FORK.into())
        );
        // An interactive session parked on the job in agent view.
        assert_eq!(session(&[process(4242, &["claude"])]), Some(FORK.into()));
        assert_eq!(
            session(&[process(7, &["claude", "attach", ORIGIN])]),
            Some(ORIGIN.into())
        );
        for processes in [
            vec![process(4243, &["claude"])],
            vec![process(8, &["claude", "attach", "unknown1"])],
            vec![process(9, &["claude", "attach", "../jobs/a2f200c9"])],
            vec![process(10, &["vim", "attach", "a2f200c9"])],
        ] {
            assert_eq!(session(&processes), None, "{processes:?}");
        }
    }

    #[test]
    fn a_codex_pane_shows_the_session_it_has_open_or_its_title_names() {
        let sandbox = Sandbox::new("codex-title", "exit 1");
        let chats = sandbox.chats();
        const PARENT: &str = "01a25a55-3d70-79d2-97c1-99737867b93b";
        const COPY: &str = "01a25a58-578a-7593-b14d-150b9115363e";
        const HELPER: &str = "01a25a59-0000-7000-8000-000000000000";
        const OTHER: &str = "01a2599b-7ae4-7b02-acf4-b9b5e9078a29";
        let day = sandbox.dir.join("codex/sessions/2026/12/09");
        std::fs::create_dir_all(&day).unwrap();
        let file = |id: &str| day.join(format!("rollout-2026-12-09T10-00-00-{id}.jsonl"));
        for (id, cwd, source) in [
            (PARENT, "/work/fk", "user"),
            (COPY, "/work/fk", "user"),
            (HELPER, "/work/fk", "subagent"),
            (OTHER, "/work/ultemist/.worktrees/rook", "user"),
        ] {
            std::fs::write(
                file(id),
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":\
                     {{\"cwd\":\"{cwd}\",\"thread_source\":\"{source}\"}}}}\n"
                ),
            )
            .unwrap();
        }
        let written = |id: &str, seconds_ago: u64| {
            std::fs::File::options()
                .append(true)
                .open(file(id))
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds_ago))
                .unwrap();
        };
        written(PARENT, 60);
        written(COPY, 30);
        written(HELPER, 1);
        std::fs::write(
            sandbox.dir.join("codex/session_index.jsonl"),
            format!(
                "{{\"id\":\"{OTHER}\",\"thread_name\":\"調べる\"}}\n\
                 {{\"id\":\"{OTHER}\",\"thread_name\":\"ノックバックを調べる\"}}\n\
                 {{\"id\":\"{PARENT}\",\"thread_name\":\"返答する\"}}\n\
                 {{\"id\":\"{COPY}\",\"thread_name\":\"返答する\"}}\n"
            ),
        )
        .unwrap();
        let session = |title: &str, reported: Option<&str>, open: Vec<PathBuf>| {
            chats.codex_session(title, reported, move || open)
        };

        // An id in the title settles it, whatever was reported.
        assert_eq!(
            session(
                &format!("返答する | fk | {COPY}"),
                Some(PARENT),
                vec![file(PARENT)]
            ),
            Some(COPY.into())
        );
        // After /fork the pane's Codex has both open and writes to the copy,
        // while the report stays on the parent; a subagent does not count.
        let both = vec![
            file(PARENT),
            file(COPY),
            file(HELPER),
            PathBuf::from("/elsewhere/rollout-x-01a25a5f-0000-7000-8000-000000000000.jsonl"),
        ];
        assert_eq!(session("", Some(PARENT), both.clone()), Some(COPY.into()));
        written(PARENT, 0);
        assert_eq!(session("", Some(PARENT), both), Some(PARENT.into()));
        written(PARENT, 60);
        // Attached to a background server, the pane opens nothing: the title's
        // name and folder, under the latest name.
        assert_eq!(
            session(
                "[ ! ] Action Required | ノックバックを調べる | ultemist",
                None,
                Vec::new()
            ),
            Some(OTHER.into())
        );
        assert_eq!(session("調べる | ultemist", None, Vec::new()), None);
        assert_eq!(
            session("ノックバックを調べる | ultemist", Some(PARENT), Vec::new()),
            Some(OTHER.into())
        );
        // A copy keeps its parent's name: the one written to last.
        assert_eq!(
            session("返答する | fk", Some(PARENT), Vec::new()),
            Some(COPY.into())
        );
        // A title naming no session leaves the report as it is, unless the
        // reported session has a name the title would show.
        assert_eq!(session("fk", Some(COPY), Vec::new()), None);
        assert_eq!(session("", Some(COPY), Vec::new()), Some(COPY.into()));
        assert_eq!(
            session(
                "fk",
                Some("01a00000-0000-7000-8000-000000000000"),
                Vec::new()
            ),
            Some("01a00000-0000-7000-8000-000000000000".into())
        );
    }

    #[test]
    fn a_codex_session_is_forked_resumed_read_only_and_deleted_with_codex() {
        let codex = format!(
            r#"
case "$1" in delete) rm "$D/codex/{FORK}"; exit 0;; esac
cat >> "$D/prompts"; echo >> "$D/prompts"
touch "$D/codex/{FORK}"
echo '{{"type":"thread.started","thread_id":"{FORK}"}}'
echo '{{"type":"item.completed","item":{{"type":"error","message":"plugin warning"}}}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"調べます。"}}}}'
echo '{{"type":"item.started","item":{{"type":"command_execution","command":"ls"}}}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"案Aは速いです。"}}}}'
echo '{{"type":"turn.completed","usage":{{}}}}'
"#
        );
        let sandbox = Sandbox::new("codex", "exit 1").with(Agent::Codex, &codex);
        let chats = sandbox.chats();
        let origin = origin_of(Agent::Codex);
        chats
            .send("w1:p2", "Q1", "Q1", "案Aの弱点は？", &origin)
            .unwrap();
        let view = wait_until(&chats, idle);
        assert_eq!(view["messages"][1]["text"], "調べます。\n\n案Aは速いです。");
        assert_eq!(view["error"], Value::Null);
        chats.send("w1:p2", "Q1", "Q1", "案Bは？", &origin).unwrap();
        wait_until(&chats, |view| {
            idle(view) && view["messages"].as_array().unwrap().len() == 4
        });

        let args = sandbox.read("args");
        let calls = args.lines().collect::<Vec<_>>();
        assert_eq!(
            calls[0],
            format!(
                "exec fork --json --skip-git-repo-check -c sandbox_mode=\"read-only\" {ORIGIN} -"
            )
        );
        assert_eq!(
            calls[1],
            format!(
                "exec resume --json --skip-git-repo-check -c sandbox_mode=\"read-only\" {FORK} -"
            )
        );
        // Commands run where the session began.
        let repo = sandbox.dir.join("repo").canonicalize().unwrap();
        let cwd = sandbox.read("cwd");
        assert_eq!(
            PathBuf::from(cwd.lines().next().unwrap())
                .canonicalize()
                .unwrap(),
            repo
        );
        let prompts = sandbox.read("prompts");
        assert!(prompts.contains("質問: Q1"), "{prompts}");
        assert!(prompts.trim_end().ends_with("案Bは？"), "{prompts}");

        chats.close("w1:p2", "Q1");
        wait_for_file_to_go(&sandbox.dir.join(format!("codex/{FORK}")));
        assert!(sandbox
            .read("args")
            .contains(&format!("delete --force {FORK}")));
    }

    #[test]
    fn an_agy_session_is_forked_over_acp_then_resumed_with_writes_denied() {
        let agy = format!(
            r#"
case "$1" in
acp)
  read -r init; echo "$init" >> "$D/acp"
  echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}'
  read -r fork; echo "$fork" >> "$D/acp"
  echo '{{"jsonrpc":"2.0","method":"session/update","params":{{}}}}'
  touch "$D/agy/conversations/{FORK}.db"
  echo '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"{FORK}"}}}}'
  cat > /dev/null
  exit 0;;
conversations) rm "$D/agy/conversations/$4.db"; exit 0;;
esac
printf '%s\n' '{{"event":"init","conversation_id":"{FORK}"}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"step_index":1,"step_type":"agent_response","text_delta":"調べ"}}}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"step_index":1,"step_type":"agent_response","text_delta":"ます。\n\n"}}}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"step_index":2,"step_type":"tool","state":"ACTIVE","tool_name":"read_file"}}}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"step_index":3,"step_type":"agent_response","text_delta":"\n"}}}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"step_index":3,"step_type":"agent_response","text_delta":"速いです。"}}}}'
printf '%s\n' '{{"event":"result","result":{{"status":"SUCCESS","response":"速いです。"}}}}'
"#
        );
        let sandbox = Sandbox::new("agy", "exit 1").with(Agent::Agy, &agy);
        let chats = sandbox.chats();
        let origin = origin_of(Agent::Agy);
        chats
            .send("w1:p2", "Q1", "Q1", "-案Aの弱点は？", &origin)
            .unwrap();
        let view = wait_until(&chats, idle);
        assert_eq!(view["error"], Value::Null, "{view}");
        assert_eq!(view["messages"][1]["text"], "調べます。\n\n速いです。");
        chats.send("w1:p2", "Q1", "Q1", "案Bは？", &origin).unwrap();
        wait_until(&chats, |view| {
            idle(view) && view["messages"].as_array().unwrap().len() == 4
        });

        let acp = sandbox.read("acp");
        assert!(acp.contains("\"method\":\"initialize\""), "{acp}");
        assert!(
            acp.contains(&format!("\"sessionId\":\"{ORIGIN}\"")),
            "{acp}"
        );
        // The first prompt spans several lines of the record of calls.
        let args = sandbox.read("args");
        assert!(args.starts_with("acp\n"), "{args}");
        let resume = format!(
            "--output-format stream-json --conversation {FORK} --settings {AGY_SETTINGS} --print="
        );
        assert_eq!(args.matches(&resume).count(), 2, "{args}");
        // The prompt is one argument even when the message starts with a dash.
        assert!(args.contains(&format!("{resume}（ここからは")), "{args}");
        assert!(args.contains("ユーザーの発言:\n-案Aの弱点は？\n"), "{args}");
        assert!(
            args.trim_end().ends_with(&format!("{resume}案Bは？")),
            "{args}"
        );
        assert!(AGY_SETTINGS.contains(r#""deny":["command(*)","write_file(*)","mcp(*)"]"#));

        chats.close("w1:p2", "Q1");
        wait_for_file_to_go(&sandbox.dir.join(format!("agy/conversations/{FORK}.db")));
        wait_for_file_to_go(&sandbox.dir.join(format!("agy/brain/{FORK}")));
        assert!(sandbox
            .read("args")
            .contains(&format!("conversations clean --yes {FORK}")));
    }

    #[test]
    fn a_failed_agy_fork_is_shown_and_nothing_is_resumed() {
        let agy = r#"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{}}'
read -r fork
echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"conversation not found"}}'
cat > /dev/null
"#;
        let sandbox = Sandbox::new("agy-fail", "exit 1").with(Agent::Agy, agy);
        let chats = sandbox.chats();
        chats
            .send("w1:p2", "Q1", "Q1", "教えて", &origin_of(Agent::Agy))
            .unwrap();
        let view = wait_until(&chats, idle);
        assert_eq!(view["error"], "conversation not found");
        assert_eq!(sandbox.read("args").trim(), "acp");
    }
}
