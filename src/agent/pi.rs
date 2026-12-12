//! Sessions backed by `pi --mode rpc`: JSONL commands on stdin, session events on stdout, one
//! process per conversation. Pi keeps its session files in tourer's own data folder, so a saved
//! conversation can be found by id before the process starts.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{Agent, Event, Memory, Options, Usage, tail};

/// The id of the startup `get_state` request; prompts use ids after it.
const STATE: u64 = 1;

pub struct Session {
    /// None when there is no process: a resume whose saved conversation is gone reports
    /// [`Event::Exited`] at spawn and drops the messages that follow it.
    child: Option<Child>,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    next_id: u64,
}

impl Session {
    pub fn spawn<T: Copy + Send + 'static>(tag: T, opts: &Options, tx: Sender<(T, Event)>) -> Result<Self> {
        let mut cmd = Agent::Pi.command();
        cmd.current_dir(opts.cwd)
            .args(["--mode", "rpc", "--system-prompt", opts.system_prompt])
            // Read-only tools only, and nothing the person installed: no MCP servers,
            // extensions, skills or prompt templates.
            .args([
                "--tools",
                "read,grep,find,ls",
                "--no-mcp",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
            ])
            .arg("--session-dir")
            .arg(session_dir()?);
        if let Some(model) = opts.model {
            cmd.args(["--model", model]);
        }
        match opts.memory {
            Memory::None => {
                cmd.arg("--no-session");
            }
            Memory::Keep => {}
            Memory::Resume(id) => match find_session(id) {
                Some(path) => {
                    cmd.args(["--session", &path]);
                }
                None => {
                    // The engine treats a guide that exits as a lost conversation and starts a
                    // new one, so report it instead of letting pi create an empty one.
                    let _ = tx.send((tag, Event::Exited(format!("no saved conversation {id}"))));
                    return Ok(Session { child: None, stdin: None, next_id: STATE + 1 });
                }
            },
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to start `pi`; is Pi installed and on PATH?")?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        thread::spawn(move || {
            let mut decoder = Decoder::default();
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                for event in decoder.decode(&v) {
                    if tx.send((tag, event)).is_err() {
                        return;
                    }
                }
            }
            let mut err = String::new();
            let _ = stderr.read_to_string(&mut err);
            let _ = tx.send((tag, Event::Exited(tail(&err))));
        });
        // Ask for the session id before the first prompt.
        let _ = write_stdin(&stdin, json!({"id": STATE, "type": "get_state"}));
        Ok(Session { child: Some(child), stdin: Some(stdin), next_id: STATE + 1 })
    }

    pub fn send(&mut self, text: &str) -> Result<()> {
        let Some(stdin) = &self.stdin else { return Ok(()) };
        let id = self.next_id;
        self.next_id += 1;
        write_stdin(stdin, json!({"id": id, "type": "prompt", "message": text}))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Where pi keeps its session files: tourer's own folder, so saved conversations can be found
/// by id and the person's own pi sessions stay separate.
fn session_dir() -> Result<PathBuf> {
    let dir = crate::daemon::data_dir()?.join("pi-sessions");
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir)
}

/// The file of a saved conversation: pi names session files `<timestamp>_<id>.jsonl` in the
/// session directory, possibly grouped in subfolders.
fn find_session(id: &str) -> Option<String> {
    let suffix = format!("_{id}.jsonl");
    let mut stack = vec![session_dir().ok()?];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if entry.file_name().to_string_lossy().ends_with(&suffix) {
                return path.to_str().map(str::to_string);
            }
        }
    }
    None
}

fn write_stdin(stdin: &Mutex<ChildStdin>, msg: Value) -> Result<()> {
    let mut stdin = stdin.lock().unwrap();
    writeln!(stdin, "{msg}")?;
    stdin.flush()?;
    Ok(())
}

#[derive(Default)]
struct Decoder {
    /// Text flowed in this run; the next assistant message is separated from it.
    text_in_turn: bool,
    turns: u64,
    usage: Usage,
    /// Why the last model call failed, kept until a later call succeeds.
    error: Option<String>,
}

impl Decoder {
    /// Turns one stdout record into zero or more events.
    fn decode(&mut self, v: &Value) -> Vec<Event> {
        match v["type"].as_str() {
            Some("message_start") if v["message"]["role"] == "assistant" && self.text_in_turn => {
                vec![Event::Text("\n\n".into())]
            }
            Some("message_update") => {
                if v["assistantMessageEvent"]["type"] == "text_delta" {
                    self.text_in_turn = true;
                    vec![Event::Text(v["assistantMessageEvent"]["delta"].as_str().unwrap_or("").into())]
                } else {
                    vec![]
                }
            }
            Some("message_end") if v["message"]["role"] == "assistant" => {
                // The message carries the tokens of the model call that produced it, and the
                // reason it ended: an error is kept only if no later call succeeds.
                self.usage += usage(&v["message"]["usage"]);
                match v["message"]["stopReason"].as_str() {
                    Some("error") => self.error = Some(message_error(&v["message"])),
                    Some("stop") | Some("toolUse") | Some("length") => self.error = None,
                    _ => {}
                }
                vec![]
            }
            Some("tool_execution_start") => vec![Event::Activity(activity(v))],
            Some("turn_end") => {
                self.turns += 1;
                vec![]
            }
            Some("agent_settled") => {
                let done = match (v["aborted"].as_bool().unwrap_or(false), self.error.take()) {
                    (true, _) => Err("aborted".to_string()),
                    (false, Some(error)) => Err(error),
                    (false, None) => Ok(format!("completed after {} model calls", self.turns)),
                };
                let usage = std::mem::take(&mut self.usage);
                self.turns = 0;
                self.text_in_turn = false;
                vec![Event::Usage(usage), Event::TurnDone(done)]
            }
            Some("response") if v["id"].as_u64() == Some(STATE) => match v["data"]["sessionId"].as_str() {
                Some(id) => vec![Event::Session(id.to_string())],
                None => vec![],
            },
            // A command pi rejected, such as a prompt during a run it will not queue.
            Some("response") if !v["success"].as_bool().unwrap_or(true) => {
                vec![Event::TurnDone(Err(v["error"].as_str().unwrap_or("the command failed").to_string()))]
            }
            _ => vec![],
        }
    }
}

/// Pi's usage, where `input` leaves the cached part out.
fn usage(u: &Value) -> Usage {
    let count = |key: &str| u[key].as_u64().unwrap_or(0);
    let cached = count("cacheRead");
    Usage { input: count("input") + cached + count("cacheWrite"), cached, output: count("output") }
}

/// A tool call, described the way the other agents describe theirs.
fn activity(v: &Value) -> String {
    let name = v["toolName"].as_str().unwrap_or("?");
    let target = ["path", "pattern"]
        .iter()
        .find_map(|key| v["args"][key].as_str())
        .unwrap_or("");
    let verb = match name {
        "read" => "Read",
        "ls" => "List",
        "grep" | "find" => "Search",
        other => other,
    };
    if target.is_empty() {
        verb.to_string()
    } else {
        format!("{verb} {target}")
    }
}

fn message_error(message: &Value) -> String {
    message["errorMessage"].as_str().unwrap_or("the model call failed").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn decode_all(decoder: &mut Decoder, records: &[Value]) -> Vec<String> {
        records.iter().flat_map(|v| decoder.decode(v)).map(|e| format!("{e:?}")).collect()
    }

    #[test]
    fn decodes_text_activity_usage_and_turn_end() {
        let mut d = Decoder::default();
        let events = decode_all(&mut d, &[
            json!({"type": "message_start", "message": {"role": "assistant"}}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "Looking"}}),
            json!({"type": "tool_execution_start", "toolName": "read", "args": {"path": "src/main.rs"}}),
            json!({"type": "message_start", "message": {"role": "assistant"}}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "around."}}),
            json!({"type": "message_end", "message": {
                "role": "assistant", "stopReason": "stop", "usage": {"input": 100, "output": 5, "cacheRead": 10},
            }}),
            json!({"type": "turn_end"}),
            json!({"type": "agent_settled", "aborted": false}),
        ]);
        assert_eq!(events, [
            r#"Text("Looking")"#,
            r#"Activity("Read src/main.rs")"#,
            r#"Text("\n\n")"#,
            r#"Text("around.")"#,
            r#"Usage(Usage { input: 110, cached: 10, output: 5 })"#,
            r#"TurnDone(Ok("completed after 1 model calls"))"#,
        ]);
    }

    #[test]
    fn reports_failed_calls_and_lost_sessions() {
        let mut d = Decoder::default();
        let events = decode_all(&mut d, &[
            json!({"id": STATE, "type": "response", "command": "get_state", "success": true,
                "data": {"sessionId": "abc"}}),
            json!({"type": "message_end", "message": {
                "role": "assistant", "stopReason": "error", "errorMessage": "boom", "usage": {},
            }}),
            json!({"type": "agent_settled", "aborted": false}),
            json!({"id": 2, "type": "response", "command": "prompt", "success": false, "error": "busy"}),
        ]);
        assert_eq!(events, [
            r#"Session("abc")"#,
            r#"Usage(Usage { input: 0, cached: 0, output: 0 })"#,
            r#"TurnDone(Err("boom"))"#,
            r#"TurnDone(Err("busy"))"#,
        ]);
    }

    /// End-to-end against the real `pi`: keep a conversation, resume it by id, and report a
    /// saved conversation that is gone. Run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "starts real pi sessions"]
    fn keeps_and_resumes_a_conversation() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let opts = |memory| Options {
            cwd,
            system_prompt: "You are a test assistant. Answer in one short sentence.",
            model: None,
            memory,
        };
        let talk = |memory, text: &str| -> Vec<Event> {
            let (tx, rx) = mpsc::channel();
            let mut session = Session::spawn((), &opts(memory), tx).unwrap();
            session.send(text).unwrap();
            let deadline = Instant::now() + Duration::from_secs(120);
            let mut events = vec![];
            while Instant::now() < deadline {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok((_, event)) => {
                        let done = matches!(event, Event::TurnDone(_));
                        events.push(event);
                        if done {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            drop(session);
            events
        };

        let events = talk(Memory::Keep, "Remember the secret word: banana. Reply with exactly: ok");
        let id = events.iter().find_map(|e| match e {
            Event::Session(id) => Some(id.clone()),
            _ => None,
        });
        let id = id.expect("no session id");
        assert!(matches!(events.last(), Some(Event::TurnDone(Ok(_)))), "{events:?}");
        let file = find_session(&id).expect("no session file");

        let events = talk(Memory::Resume(&id), "What secret word did I tell you? Reply with just the word.");
        let answer: String = events
            .iter()
            .filter_map(|e| match e {
                Event::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(answer.contains("banana"), "{answer:?}");
        assert!(matches!(events.last(), Some(Event::TurnDone(Ok(_)))), "{events:?}");

        let events = talk(Memory::Resume("no-such-session"), "hello");
        assert!(matches!(events.as_slice(), [Event::Exited(_)]), "{events:?}");

        std::fs::remove_file(file).unwrap();
    }
}