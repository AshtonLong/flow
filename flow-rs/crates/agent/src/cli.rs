//! Runs a coding agent's command-line app once, without tools other than web
//! search if the user allows it, and reads its answer.
//!
//! Each runs in a new empty folder, so no project's instructions are picked up,
//! with everything it could act through switched off: the text it is given may
//! come from anyone. Flags as of 2026-12: Codex 0.166, Claude Code 2.1,
//! OpenCode 2.6, Antigravity 1.6.

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use flow_core::config::ReflowAgent;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::prompt::system;
use crate::{AgentError, ErrorKind, find};

/// The default when the user picked no model: an agent's own default is chosen for
/// programming, and Claude's is slow for a sentence.
const CLAUDE_MODEL: &str = "haiku";

/// How long a sign-in check or a model list may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// OpenCode's agent of ours: no tools at all.
const OPENCODE_AGENT: &str = "flow-reflow";

/// Whether the agent may search the web.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Search {
    Off,
    On,
    /// With any of the providers OpenCode offers, as nobody picked one in it yet.
    AnyProvider,
}

/// What OpenCode says when it wanted to ask which search provider to use.
const OPENCODE_ASKED: &str = "cannot answer: Web Search";

/// Codex's tools and the instructions that come with them, off.
const CODEX_OFF: [&str; 11] = [
    "features.shell_tool=false",
    "features.unified_exec=false",
    "features.apps=false",
    "features.plugins=false",
    "features.multi_agent=false",
    "features.goals=false",
    "tools.view_image=false",
    "include_permissions_instructions=false",
    "include_environment_context=false",
    "include_apps_instructions=false",
    // The user's own AGENTS.md is about code.
    "project_doc_max_bytes=0",
];

/// One run of an agent.
#[derive(Debug, Default, PartialEq)]
struct Invocation {
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
    stdin: String,
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

fn invocation(agent: ReflowAgent, model: &str, prompt: &str, search: Search, folder: &Path) -> Invocation {
    let may_search = search != Search::Off;
    let system = system(may_search);
    let mut run = Invocation { stdin: prompt.into(), ..Invocation::default() };
    let model_flag = |args: &mut Vec<String>, flag: &str, model: &str| {
        if !model.is_empty() {
            args.extend([flag.to_string(), model.to_string()]);
        }
    };
    match agent {
        ReflowAgent::Codex => {
            run.args = strings(&[
                "exec",
                "--ephemeral",
                "--ignore-user-config",
                "--ignore-rules",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--color",
                "never",
                "-c",
                "model_reasoning_effort=\"low\"",
            ]);
            run.args.extend(CODEX_OFF.iter().flat_map(|setting| ["-c".to_string(), setting.to_string()]));
            let search = if may_search { "live" } else { "disabled" };
            run.args.extend(["-c".into(), format!("web_search=\"{search}\"")]);
            // JSON strings are valid TOML strings.
            let file = json!(folder.join(SYSTEM_FILE).to_string_lossy());
            run.args.extend(["-c".into(), format!("model_instructions_file={file}")]);
            model_flag(&mut run.args, "--model", model);
            run.args.push("-".into());
        }
        ReflowAgent::Claude => {
            let tools = if may_search { "WebSearch" } else { "" };
            run.args = strings(&[
                "-p",
                "--output-format",
                "json",
                "--tools",
                tools,
                "--strict-mcp-config",
                "--setting-sources",
                "",
                "--disable-slash-commands",
                "--no-session-persistence",
                "--effort",
                "low",
                "--system-prompt",
                &system,
            ]);
            if may_search {
                run.args.extend(strings(&["--allowedTools", tools]));
            }
            model_flag(&mut run.args, "--model", if model.is_empty() { CLAUDE_MODEL } else { model });
        }
        ReflowAgent::Antigravity => {
            // It has no switch for tools or a system prompt, and reads no prompt from stdin.
            let deny = ["command(*)", "read_file(*)", "write_file(*)", "read_url(*)", "execute_url(*)", "mcp(*)"];
            let settings = json!({ "toolPermission": "strict", "permissions": { "allow": [], "deny": deny } });
            run.args = strings(&["--output-format", "json", "--sandbox", "--disable-slash-commands", "--settings"]);
            run.args.push(settings.to_string());
            model_flag(&mut run.args, "--model", model);
            run.args.extend(["-p".into(), format!("{system}\n\n{prompt}")]);
            run.stdin = String::new();
        }
        ReflowAgent::Opencode => {
            run.args = strings(&[
                "run",
                "--standalone",
                "--archived",
                "--title",
                "Flow",
                "--format",
                "json",
                "--agent",
                OPENCODE_AGENT,
            ]);
            model_flag(&mut run.args, "--model", model);
            // Added to the user's own configuration, which holds their providers.
            let mut config = json!({
                "share": "disabled",
                "agent": { OPENCODE_AGENT: {
                    "mode": "primary",
                    "description": "Writes text for Flow",
                    "prompt": system,
                    "permission": { "*": "deny" },
                    "tools": { "*": false },
                } },
            });
            if may_search {
                config["agent"][OPENCODE_AGENT]["permission"]["websearch"] = json!("allow");
                config["agent"][OPENCODE_AGENT]["tools"]["websearch"] = json!(true);
            }
            if search == Search::AnyProvider {
                config["websearch"] = json!({ "provider": "random" });
            }
            run.env.push(("OPENCODE_CONFIG_CONTENT", config.to_string()));
        }
        ReflowAgent::Local => {}
    }
    run
}

/// Holds [`system`] for agents that take it as a file.
const SYSTEM_FILE: &str = "instructions.md";

fn command(executable: &Path, folder: &Path) -> Command {
    let mut command = Command::new(executable);
    command
        .current_dir(folder)
        .env("PATH", find::path_for(executable))
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Its own group, so that stopping it also stops what it started.
    #[cfg(unix)]
    command.process_group(0);
    // CREATE_NO_WINDOW: these are console programs.
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

/// Stops an agent and its children: npm's launchers run the real program as a child.
fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    let mut kill = if cfg!(windows) {
        let mut kill = std::process::Command::new("taskkill");
        kill.args(["/T", "/F", "/PID", &pid.to_string()]);
        kill
    } else {
        let mut kill = std::process::Command::new("kill");
        kill.args(["-KILL", "--", &format!("-{pid}")]);
        kill
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        kill.creation_flags(0x0800_0000);
    }
    let _ = kill.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Writes `stdin` and collects the output, until `timeout` or `cancel`.
async fn finish(
    mut child: Child,
    stdin: String,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Output, AgentError> {
    let pid = child.id();
    let input = child.stdin.take();
    let feed = async move {
        // An agent that exits early closes the pipe; its exit says why.
        if let Some(mut input) = input {
            let _ = input.write_all(stdin.as_bytes()).await;
        }
    };
    let work = async { tokio::join!(feed, child.wait_with_output()).1 };
    let failed = tokio::select! {
        biased;
        () = cancel.cancelled() => AgentError::cancelled(),
        output = work => return output.map_err(|err| AgentError::failed(format!("The agent failed: {err}"))),
        () = tokio::time::sleep(timeout) => AgentError::new(ErrorKind::Timeout, "The agent took too long"),
    };
    let _ = tokio::task::spawn_blocking(move || kill_tree(pid)).await;
    Err(failed)
}

fn folder() -> Result<tempfile::TempDir, AgentError> {
    tempfile::Builder::new()
        .prefix("flow-reflow-")
        .tempdir()
        .map_err(|err| AgentError::failed(format!("Can't create a temporary folder: {err}")))
}

fn spawn(command: &mut Command, agent: ReflowAgent) -> Result<Child, AgentError> {
    command.spawn().map_err(|err| AgentError::failed(format!("Can't start {}: {err}", agent.name())))
}

/// Runs the agent with a few arguments and no input, for the checks.
async fn check(agent: ReflowAgent, executable: &Path, args: &[&str]) -> Result<Output, AgentError> {
    let folder = folder()?;
    let child = spawn(command(executable, folder.path()).args(args), agent)?;
    finish(child, String::new(), CHECK_TIMEOUT, &CancellationToken::new()).await
}

/// Whether the agent has an account to use. `None` when it cannot be told.
pub(crate) async fn signed_in(agent: ReflowAgent, executable: &Path) -> Option<bool> {
    match agent {
        ReflowAgent::Codex => Some(check(agent, executable, &["login", "status"]).await.ok()?.status.success()),
        ReflowAgent::Antigravity => Some(check(agent, executable, &["login", "--status"]).await.ok()?.status.success()),
        ReflowAgent::Claude => {
            let output = check(agent, executable, &["auth", "status"]).await.ok()?;
            serde_json::from_slice::<Value>(&output.stdout).ok()?.get("loggedIn")?.as_bool()
        }
        ReflowAgent::Opencode | ReflowAgent::Local => None,
    }
}

/// How to sign in, for the error.
pub(crate) fn signed_out(agent: ReflowAgent) -> AgentError {
    let how = match agent {
        ReflowAgent::Codex => "codex login",
        ReflowAgent::Claude => "claude",
        ReflowAgent::Antigravity => "agy login",
        ReflowAgent::Opencode => "opencode auth login",
        ReflowAgent::Local => return AgentError::failed("The local model refused access"),
    };
    AgentError::new(ErrorKind::SignedOut, format!("{} is signed out: run \"{how}\" in a terminal", agent.name()))
}

/// Asks the agent for a reply to `prompt`.
pub(crate) async fn ask(
    agent: ReflowAgent,
    executable: &Path,
    model: &str,
    prompt: &str,
    search: Search,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, AgentError> {
    // Signed out, Codex retries for 15 seconds and Antigravity opens a browser. The others say so at once.
    if matches!(agent, ReflowAgent::Codex | ReflowAgent::Antigravity)
        && signed_in(agent, executable).await == Some(false)
    {
        return Err(signed_out(agent));
    }
    let folder = folder()?;
    tokio::fs::write(folder.path().join(SYSTEM_FILE), system(search != Search::Off))
        .await
        .map_err(|err| AgentError::failed(format!("Can't write to the temporary folder: {err}")))?;
    let run_with = async |search| {
        let run = invocation(agent, model, prompt, search, folder.path());
        let child = spawn(command(executable, folder.path()).args(&run.args).envs(run.env), agent)?;
        let output = finish(child, run.stdin, timeout, cancel).await?;
        let reply = read_output(agent, &String::from_utf8_lossy(&output.stdout), output.status.success());
        Ok((output, reply))
    };
    let (mut output, mut reply) = run_with(search).await?;
    if search == Search::On && reply.as_ref().is_err_and(|err| err.to_string().contains(OPENCODE_ASKED)) {
        // Turning search on in Flow is the "allow" it asked for. A choice made in OpenCode is left alone.
        (output, reply) = run_with(Search::AnyProvider).await?;
    }
    if let Err(err) = &reply {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log::warn!(target: "reflow", "{} ({}): {err}; {}", agent.as_str(), output.status, last_line(&stderr));
    }
    reply
}

/// The last line with something on it, short enough for a log or the overlay.
fn last_line(text: &str) -> String {
    let line = text.lines().rev().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    line.chars().take(300).collect()
}

/// An agent's own error message, or a general one.
fn refused(agent: ReflowAgent, message: &str) -> AgentError {
    let lower = message.to_lowercase();
    if ["not logged in", "not signed in", "/login", "401 unauthorized"].iter().any(|sign| lower.contains(sign)) {
        return signed_out(agent);
    }
    let message = last_line(message);
    if message.is_empty() {
        AgentError::failed(format!("{} gave no answer", agent.name()))
    } else {
        AgentError::failed(format!("{}: {message}", agent.name()))
    }
}

/// The answer in what an agent printed.
fn read_output(agent: ReflowAgent, stdout: &str, success: bool) -> Result<String, AgentError> {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    match agent {
        ReflowAgent::Claude => {
            let result: Value = serde_json::from_str(stdout.trim()).unwrap_or_default();
            let reply = text(&result, "result");
            let failed = result.get("is_error").and_then(Value::as_bool).unwrap_or(true);
            if success && !failed { Ok(reply) } else { Err(refused(agent, &reply)) }
        }
        ReflowAgent::Antigravity => {
            // Notices can come before the result.
            let results = stdout.lines().rev().filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok());
            let result = results.into_iter().find(|value| value.get("status").is_some()).unwrap_or_default();
            if text(&result, "status") == "SUCCESS" {
                Ok(text(&result, "response"))
            } else {
                Err(refused(agent, &text(&result, "error")))
            }
        }
        ReflowAgent::Opencode => {
            let events = stdout.lines().filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok());
            let mut reply = String::new();
            for event in events {
                match text(&event, "type").as_str() {
                    "text" => reply += event.pointer("/part/text").and_then(Value::as_str).unwrap_or_default(),
                    "error" => {
                        let error = event.get("error").cloned().unwrap_or_default();
                        let nested = error.pointer("/data/message").and_then(Value::as_str);
                        return Err(refused(agent, nested.unwrap_or(&text(&error, "message"))));
                    }
                    _ => {}
                }
            }
            if success { Ok(reply) } else { Err(refused(agent, "")) }
        }
        ReflowAgent::Codex | ReflowAgent::Local => {
            if success {
                Ok(stdout.to_string())
            } else {
                Err(refused(agent, ""))
            }
        }
    }
}

/// The models the agent offers, as `(id, name)`. Empty when it does not say.
pub(crate) async fn models(agent: ReflowAgent, executable: &Path) -> Vec<(String, String)> {
    let named = |id: &str, name: &str| (id.to_string(), name.to_string());
    match agent {
        // The CLI's aliases for the newest of each.
        ReflowAgent::Claude => vec![named("haiku", "Haiku"), named("sonnet", "Sonnet"), named("opus", "Opus")],
        ReflowAgent::Codex => codex_models().unwrap_or_default(),
        ReflowAgent::Opencode => match check(agent, executable, &["models"]).await {
            Ok(output) if output.status.success() => {
                let list = String::from_utf8_lossy(&output.stdout).into_owned();
                list.lines().map(str::trim).filter(|id| id.contains('/')).map(|id| named(id, id)).collect()
            }
            _ => Vec::new(),
        },
        ReflowAgent::Antigravity => match check(agent, executable, &["models"]).await {
            Ok(output) if output.status.success() => antigravity_models(&String::from_utf8_lossy(&output.stdout)),
            _ => Vec::new(),
        },
        ReflowAgent::Local => Vec::new(),
    }
}

/// `agy models` prints a slug and a display name per line.
fn antigravity_models(list: &str) -> Vec<(String, String)> {
    list.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (id, name) = line.split_once(char::is_whitespace).unwrap_or((line, line));
            let slug = id.contains('-')
                && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-.".contains(c));
            slug.then(|| (id.to_string(), name.trim().to_string()))
        })
        .collect()
}

/// The list Codex keeps in its own folder; it has no command for it.
fn codex_models() -> Option<Vec<(String, String)>> {
    let folder = match std::env::var_os("CODEX_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => dir.into(),
        None => find::home()?.join(".codex"),
    };
    let cache = std::fs::read(folder.join("models_cache.json")).ok()?;
    let cache: Value = serde_json::from_slice(&cache).ok()?;
    let listed = cache.get("models")?.as_array()?.iter().filter(|m| m["visibility"] == "list");
    Some(
        listed
            .filter_map(|m| {
                let id = m["slug"].as_str()?;
                Some((id.to_string(), m["display_name"].as_str().unwrap_or(id).to_string()))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(agent: ReflowAgent, model: &str) -> Invocation {
        invocation(agent, model, "PROMPT", Search::Off, Path::new("/tmp/x"))
    }

    fn opencode_config(run: &Invocation) -> Value {
        serde_json::from_str(&run.env[0].1).unwrap()
    }

    fn has(run: &Invocation, args: &[&str]) -> bool {
        run.args.windows(args.len()).any(|window| window == args)
    }

    #[test]
    fn every_agent_runs_without_tools() {
        let codex = run(ReflowAgent::Codex, "");
        assert!(has(&codex, &["--sandbox", "read-only"]) && has(&codex, &["-c", "features.shell_tool=false"]));
        assert!(has(&run(ReflowAgent::Claude, ""), &["--tools", ""]));
        let opencode = run(ReflowAgent::Opencode, "");
        let config = opencode_config(&opencode);
        assert_eq!(config["agent"][OPENCODE_AGENT]["tools"]["*"], false);
        assert_eq!(config["agent"][OPENCODE_AGENT]["permission"]["*"], "deny");
        let agy = run(ReflowAgent::Antigravity, "");
        let at = agy.args.iter().position(|arg| arg == "--settings").unwrap();
        let settings: Value = serde_json::from_str(&agy.args[at + 1]).unwrap();
        assert!(settings["permissions"]["deny"].as_array().unwrap().contains(&json!("command(*)")));
        assert!(agy.args.iter().all(|arg| arg != "--dangerously-skip-permissions"));
    }

    #[test]
    fn web_search_is_the_only_tool_that_can_be_allowed() {
        let on = |agent| invocation(agent, "", "PROMPT", Search::On, Path::new("/tmp/x"));
        let codex = on(ReflowAgent::Codex);
        assert!(has(&codex, &["-c", "web_search=\"live\""]) && has(&codex, &["-c", "features.shell_tool=false"]));
        assert!(has(&run(ReflowAgent::Codex, ""), &["-c", "web_search=\"disabled\""]));
        assert!(has(&on(ReflowAgent::Claude), &["--tools", "WebSearch"]));
        assert!(has(&on(ReflowAgent::Claude), &["--allowedTools", "WebSearch"]));
        let config = opencode_config(&on(ReflowAgent::Opencode));
        assert_eq!(config["agent"][OPENCODE_AGENT]["permission"], json!({ "*": "deny", "websearch": "allow" }));
        assert_eq!(config["agent"][OPENCODE_AGENT]["tools"], json!({ "*": false, "websearch": true }));
        assert!(config.get("websearch").is_none(), "the user's own provider");
        let prompt = |run: &Invocation| run.args.iter().any(|arg| arg.contains("You can search the web"));
        assert!(prompt(&on(ReflowAgent::Claude)) && !prompt(&run(ReflowAgent::Claude, "")));
    }

    #[test]
    fn a_model_is_named_only_when_picked() {
        for agent in [ReflowAgent::Codex, ReflowAgent::Antigravity, ReflowAgent::Opencode] {
            assert!(!run(agent, "").args.iter().any(|arg| arg == "--model"), "{agent:?}");
        }
        assert!(has(&run(ReflowAgent::Claude, ""), &["--model", "haiku"]));
        for agent in [ReflowAgent::Codex, ReflowAgent::Claude, ReflowAgent::Antigravity, ReflowAgent::Opencode] {
            assert!(has(&run(agent, "m-1"), &["--model", "m-1"]), "{agent:?}");
        }
    }

    #[test]
    fn the_text_goes_through_stdin_where_it_can() {
        for agent in [ReflowAgent::Codex, ReflowAgent::Claude, ReflowAgent::Opencode] {
            let run = run(agent, "");
            assert_eq!(run.stdin, "PROMPT");
            assert!(!run.args.iter().any(|arg| arg.contains("PROMPT")), "{agent:?}");
            // Windows refuses line breaks in the arguments of a .cmd launcher.
            assert!(!run.args.iter().any(|arg| arg.contains('\n')), "{agent:?}");
        }
        assert!(run(ReflowAgent::Antigravity, "").args.last().unwrap().ends_with("PROMPT"));
    }

    #[test]
    fn reads_each_agents_answer() {
        let ok = |agent, stdout: &str| read_output(agent, stdout, true).unwrap();
        assert_eq!(ok(ReflowAgent::Codex, "<insert>a</insert>\n"), "<insert>a</insert>\n");
        assert_eq!(ok(ReflowAgent::Claude, r#"{"type":"result","is_error":false,"result":"a"}"#), "a");
        let agy = "note\n{\"status\":\"SUCCESS\",\"response\":\"a\\n\"}\n";
        assert_eq!(ok(ReflowAgent::Antigravity, agy), "a\n");
        let opencode = "{\"type\":\"step_start\"}\n{\"type\":\"text\",\"part\":{\"text\":\"a\"}}\n\
                        {\"type\":\"text\",\"part\":{\"text\":\"b\"}}\n{\"type\":\"step_finish\"}\n";
        assert_eq!(ok(ReflowAgent::Opencode, opencode), "ab");
    }

    #[test]
    fn passes_on_why_an_agent_failed() {
        let limit = r#"{"type":"error","error":{"type":"provider.free-limit","message":"Free usage limit reached."}}"#;
        let err = read_output(ReflowAgent::Opencode, limit, false).unwrap_err();
        assert_eq!(err.to_string(), "OpenCode: Free usage limit reached.");
        let claude = r#"{"is_error":true,"result":"Not logged in · Please run /login"}"#;
        assert_eq!(read_output(ReflowAgent::Claude, claude, false).unwrap_err().kind, ErrorKind::SignedOut);
        let agy = r#"{"status":"ERROR","response":"","error":"quota exhausted"}"#;
        assert_eq!(
            read_output(ReflowAgent::Antigravity, agy, false).unwrap_err().to_string(),
            "Antigravity: quota exhausted"
        );
        for agent in ReflowAgent::ALL {
            assert!(read_output(agent, "", false).is_err(), "{agent:?}");
        }
    }

    #[test]
    fn reads_antigravitys_model_list() {
        let list = "Fetching available models...\ngemini-3.1-pro-high   Gemini 3.1 Pro (High)\n\ngemini-4-flash\n";
        assert_eq!(
            antigravity_models(list),
            [
                ("gemini-3.1-pro-high".to_string(), "Gemini 3.1 Pro (High)".to_string()),
                ("gemini-4-flash".to_string(), "gemini-4-flash".to_string())
            ]
        );
    }

    #[cfg(unix)]
    mod processes {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;
        use std::time::Instant;

        use super::*;

        fn script(dir: &Path, body: &str) -> PathBuf {
            let path = dir.join("agent");
            fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        async fn asked(path: &Path, agent: ReflowAgent, cancel: &CancellationToken) -> Result<String, AgentError> {
            ask(agent, path, "", "PROMPT", Search::On, Duration::from_secs(20), cancel).await
        }

        #[tokio::test]
        async fn runs_in_an_empty_folder_and_reads_the_reply() {
            let dir = tempfile::tempdir().unwrap();
            let body = "[ \"$1\" = login ] && exit 0\necho \"$(ls) $(cat)\"\n";
            let reply = asked(&script(dir.path(), body), ReflowAgent::Codex, &CancellationToken::new()).await;
            assert_eq!(reply.unwrap(), "instructions.md PROMPT\n");
        }

        #[tokio::test]
        async fn searches_with_any_provider_when_opencode_has_none_yet() {
            let dir = tempfile::tempdir().unwrap();
            let body = r#"case "$OPENCODE_CONFIG_CONTENT" in
                *'"provider":"random"'*) echo '{"type":"text","part":{"text":"found"}}';;
                *) echo '{"type":"error","error":{"message":"Cancelled a request for input this run cannot answer: Web Search"}}'; exit 1;;
                esac"#;
            let reply = asked(&script(dir.path(), body), ReflowAgent::Opencode, &CancellationToken::new()).await;
            assert_eq!(reply.unwrap(), "found");
        }

        #[tokio::test]
        async fn a_signed_out_agent_is_not_asked() {
            let dir = tempfile::tempdir().unwrap();
            let asked_file = dir.path().join("asked");
            let body = format!("[ \"$1\" = login ] && exit 1\ntouch '{}'\n", asked_file.display());
            for agent in [ReflowAgent::Codex, ReflowAgent::Antigravity] {
                let err = asked(&script(dir.path(), &body), agent, &CancellationToken::new()).await.unwrap_err();
                assert_eq!(err.kind, ErrorKind::SignedOut);
            }
            assert!(!asked_file.exists());
        }

        #[tokio::test]
        async fn cancelling_stops_the_agent_and_its_children() {
            let dir = tempfile::tempdir().unwrap();
            let alive = dir.path().join("alive");
            // The child would create the file a second after being cancelled.
            let body = format!("(sleep 1.5; touch '{}') &\nwait\n", alive.display());
            let path = script(dir.path(), &body);
            let cancel = CancellationToken::new();
            let stop = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                stop.cancel();
            });
            let started = Instant::now();
            let err = asked(&path, ReflowAgent::Claude, &cancel).await.unwrap_err();
            assert_eq!(err.kind, ErrorKind::Cancelled);
            assert!(started.elapsed() < Duration::from_millis(1400));
            tokio::time::sleep(Duration::from_millis(1700)).await;
            assert!(!alive.exists());
        }
    }
}
