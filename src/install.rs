//! `provenance install` / `uninstall`: a git hook that stamps agent commits,
//! Claude Code and Codex hooks that keep live session records, a Pi
//! extension that does both jobs for Pi, and the `provenance mcp` server in
//! Claude Code and Codex.
//!
//! The git hook is a config-defined hook (`hook.provenance.*` in the global
//! git config), which git runs alongside each repository's own hooks, so
//! nothing in `.git/hooks` or `core.hooksPath` is displaced.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

const SESSION_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PostToolUse",
    "Stop",
    "SessionEnd",
];

pub struct Paths {
    pub claude_settings: PathBuf,
    pub codex_hooks: PathBuf,
    pub pi_agent: PathBuf,
}

impl Paths {
    pub fn new(home: &Path) -> Self {
        Paths {
            claude_settings: home.join(".claude/settings.json"),
            codex_hooks: home.join(".codex/hooks.json"),
            pi_agent: crate::sessions::pi_agent_dir(home),
        }
    }

    fn pi_extension(&self) -> PathBuf {
        self.pi_agent.join("extensions/provenance.ts")
    }
}

/// First line of the Pi extension, so `uninstall` only removes its own file.
const PI_MARKER: &str = "// provenance: managed file, removed by `provenance uninstall`.";

/// Pi passes no session ID to the commands it runs and has no hook config, so
/// this extension sets `PI_SESSION_ID` for commit stamps and reports session
/// events to `provenance hook pi`, as the other harnesses' hooks do.
pub fn pi_extension(bin: &Path) -> String {
    let bin = serde_json::to_string(&bin.to_string_lossy()).unwrap_or_default();
    format!(
        r#"{PI_MARKER}
// Gives commands Pi runs the session ID (PI_SESSION_ID) for commit stamps,
// and records session events for `provenance prs`.
import {{ spawn }} from "node:child_process";

const BIN = {bin};

export default function (pi: any) {{
  // Events go out one at a time, in order, so a slow hook can't let an older
  // event overwrite a newer one. Each waits at most 3 seconds.
  let queue: Promise<void> = Promise.resolve();
  const deliver = (payload: string) =>
    new Promise<void>((resolve) => {{
      try {{
        const child = spawn(BIN, ["hook", "pi"], {{ stdio: ["pipe", "ignore", "ignore"] }});
        const timer = setTimeout(() => {{
          try {{ child.kill(); }} catch {{}}
          resolve();
        }}, 3000);
        const done = () => {{ clearTimeout(timer); resolve(); }};
        child.on("close", done);
        child.on("error", done);
        child.stdin.on("error", () => {{}});
        child.stdin.end(payload);
      }} catch {{
        resolve();
      }}
    }});
  const send = (event: string, ctx: any): Promise<void> => {{
    const id = ctx?.sessionManager?.getSessionId?.();
    if (!id) return queue;
    process.env.PI_SESSION_ID = id;
    const payload = JSON.stringify({{
      session_id: id,
      cwd: ctx.cwd,
      hook_event_name: event,
      transcript_path: ctx.sessionManager.getSessionFile?.(),
    }});
    queue = queue.then(() => deliver(payload));
    return queue;
  }};
  pi.on("session_start", (_e: any, ctx: any) => send("SessionStart", ctx));
  pi.on("agent_start", (_e: any, ctx: any) => send("UserPromptSubmit", ctx));
  pi.on("tool_execution_end", (_e: any, ctx: any) => send("PostToolUse", ctx));
  pi.on("agent_end", (_e: any, ctx: any) => send("Stop", ctx));
  // Returned promises let Pi wait for delivery, including at shutdown.
  pi.on("session_shutdown", (_e: any, ctx: any) => send("SessionEnd", ctx));
}}
"#
    )
}

pub fn install(home: &Path, bin: &Path, dry_run: bool) -> Result<Vec<String>> {
    let p = Paths::new(home);
    let mut done = Vec::new();

    if !config_hooks_supported() {
        bail!(
            "this git doesn't run hooks defined in config (hook.<name>.command); \
             provenance needs a newer git for commit stamps"
        );
    }
    if !dry_run {
        git_global(&[
            "--replace-all",
            "hook.provenance.event",
            "prepare-commit-msg",
        ])?;
        git_global(&["hook.provenance.command", &format!("{} stamp", quote(bin))])?;
    }
    done.push(
        "git: hook.provenance in global config (stamps agent commits; repositories' own hooks still run)"
            .into(),
    );

    for (file, harness, label) in [
        (&p.claude_settings, "claude-code", "Claude Code"),
        (&p.codex_hooks, "codex", "Codex"),
    ] {
        let mut doc = read_json(file)?;
        let added = add_session_hooks(&mut doc, &format!("{} hook {harness}", quote(bin)));
        if added > 0 && !dry_run {
            write_json_with_backup(file, &doc)?;
        }
        done.push(format!(
            "{label}: {added} hook events added to {}",
            file.display()
        ));
    }

    done.extend(register_mcp(home, bin, dry_run)?);

    // Only where Pi has been used: its folder exists.
    if p.pi_agent.is_dir() {
        let path = p.pi_extension();
        let fresh = write_pi_extension(&path, &pi_extension(bin), dry_run)?;
        done.push(format!(
            "Pi: extension {} {}",
            path.display(),
            if fresh {
                "already up to date"
            } else {
                "written (session ID for stamps, live status)"
            }
        ));
    }
    Ok(done)
}

pub fn uninstall(home: &Path, dry_run: bool) -> Result<Vec<String>> {
    let p = Paths::new(home);
    let mut done = Vec::new();
    done.extend(remove_pull_agent(home, dry_run)?);
    if git_global_get("hook.provenance.command").is_some() {
        if !dry_run {
            git_global(&["--remove-section", "hook.provenance"])?;
        }
        done.push("git: removed hook.provenance from global config".into());
    }
    for (file, label, positional) in [
        (&p.claude_settings, "Claude Code", false),
        (&p.codex_hooks, "Codex", true),
    ] {
        if !file.exists() {
            continue;
        }
        let mut doc = read_json(file)?;
        let removed = remove_session_hooks(&mut doc, positional);
        if removed > 0 && !dry_run {
            write_json_with_backup(file, &doc)?;
        }
        done.push(format!(
            "{label}: {removed} hook entries removed from {}",
            file.display()
        ));
    }
    for (cli, label, remove) in MCP_CLIS {
        if !cli_installed(cli) {
            continue;
        }
        match mcp_registration(home, cli)? {
            Registration::Ours => {
                if !dry_run {
                    run_cli(cli, remove)?;
                }
                done.push(format!("{label}: removed the provenance MCP server"));
            }
            Registration::Foreign(cmd) => done.push(format!(
                "{label}: left the MCP server named provenance alone; it runs {cmd}, not `provenance mcp`"
            )),
            Registration::Absent => {}
        }
    }
    let ext = p.pi_extension();
    if pi_extension_owner(&ext)? == Owner::Ours {
        if !dry_run {
            std::fs::remove_file(&ext).with_context(|| format!("removing {}", ext.display()))?;
        }
        done.push(format!("Pi: removed extension {}", ext.display()));
    }
    Ok(done)
}

/// Each harness CLI that registers MCP servers, and its remove command.
const MCP_CLIS: [(&str, &str, &[&str]); 2] = [
    (
        "claude",
        "Claude Code",
        &["mcp", "remove", "--scope", "user", "provenance"],
    ),
    ("codex", "Codex", &["mcp", "remove", "provenance"]),
];

/// Register `provenance mcp` with each harness CLI that is installed, through
/// the CLI's own command. A server already named provenance that runs
/// something else is left alone.
fn register_mcp(home: &Path, bin: &Path, dry_run: bool) -> Result<Vec<String>> {
    let bin = bin.to_string_lossy();
    let mut done = Vec::new();
    for (cli, label, _) in MCP_CLIS {
        if !cli_installed(cli) {
            continue;
        }
        match mcp_registration(home, cli)? {
            Registration::Ours => {
                done.push(format!("{label}: provenance MCP server already registered"));
                continue;
            }
            Registration::Foreign(cmd) => {
                done.push(format!(
                    "{label}: an MCP server named provenance already runs {cmd}; left it alone, so sessions won't get send and reply"
                ));
                continue;
            }
            Registration::Absent => {}
        }
        let scope: &[&str] = if cli == "claude" {
            &["--scope", "user"]
        } else {
            &[]
        };
        let args: Vec<&str> = ["mcp", "add"]
            .into_iter()
            .chain(scope.iter().copied())
            .chain(["provenance", "--", &bin, "mcp"])
            .collect();
        if !dry_run {
            run_cli(cli, &args)?;
        }
        done.push(format!(
            "{label}: provenance MCP server registered (send, reply and needs_you tools)"
        ));
    }
    Ok(done)
}

fn cli_installed(cli: &str) -> bool {
    Command::new(cli).arg("--version").output().is_ok()
}

/// Whose MCP server is registered under the name provenance.
#[derive(Debug, PartialEq)]
enum Registration {
    Absent,
    Ours,
    /// Someone else's, with the command it runs.
    Foreign(String),
}

/// The provenance server entry: Claude Code's user scope in `~/.claude.json`,
/// which `claude mcp add --scope user` writes, or `codex mcp get --json`.
fn mcp_registration(home: &Path, cli: &str) -> Result<Registration> {
    if cli == "claude" {
        let doc = read_json(&home.join(".claude.json"))?;
        return Ok(classify(doc.pointer("/mcpServers/provenance")));
    }
    let out = Command::new(cli)
        .args(["mcp", "get", "provenance", "--json"])
        .output()
        .with_context(|| format!("running {cli}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("No MCP server named") {
            return Ok(Registration::Absent);
        }
        bail!("`{cli} mcp get provenance` failed: {}", err.trim());
    }
    let doc: Value = serde_json::from_slice(&out.stdout)
        .with_context(|| format!("reading `{cli} mcp get provenance --json`"))?;
    Ok(classify(doc.get("transport")))
}

/// Ours only if it runs a binary named provenance with the single argument `mcp`.
fn classify(entry: Option<&Value>) -> Registration {
    let Some(entry) = entry else {
        return Registration::Absent;
    };
    let command = entry
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args: Vec<&str> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if Path::new(command)
        .file_name()
        .is_some_and(|n| n == "provenance")
        && args == ["mcp"]
    {
        Registration::Ours
    } else if command.is_empty() {
        Registration::Foreign(
            entry
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("a remote server")
                .into(),
        )
    } else {
        Registration::Foreign(command.into())
    }
}

fn run_cli(cli: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(cli)
        .args(args)
        .output()
        .with_context(|| format!("running {cli}"))?;
    if !out.status.success() {
        bail!(
            "`{cli} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Owner {
    Absent,
    Ours,
    NotOurs,
}

/// Whose file is at `path`: ours only if it's a regular file (not a symlink)
/// whose first line is exactly the marker. Read errors other than "not found"
/// are errors, never permission to write.
fn pi_extension_owner(path: &Path) -> Result<Owner> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Owner::Absent),
        Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
    };
    if !meta.file_type().is_file() {
        return Ok(Owner::NotOurs);
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let first = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
    Ok(if first == PI_MARKER.as_bytes() {
        Owner::Ours
    } else {
        Owner::NotOurs
    })
}

/// Writes the extension unless an identical copy is there; returns whether it
/// was already up to date. Refuses anything that isn't ours, and replaces by
/// renaming a new file over the path, so a symlink is never followed.
fn write_pi_extension(path: &Path, content: &str, dry_run: bool) -> Result<bool> {
    match pi_extension_owner(path)? {
        Owner::NotOurs => bail!(
            "{} exists and isn't provenance's; leaving it alone",
            path.display()
        ),
        Owner::Ours if std::fs::read(path)? == content.as_bytes() => return Ok(true),
        _ => {}
    }
    if dry_run {
        return Ok(false);
    }
    let dir = path.parent().context("extension folder")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".provenance.ts.{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    use std::io::Write;
    let written = f.write_all(content.as_bytes()).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(false)
}

/// Append one hook group per event, after any existing groups: Codex keys its
/// hook approvals by position, so existing entries must keep their indices.
pub fn add_session_hooks(doc: &mut Value, command: &str) -> usize {
    let hooks = doc
        .as_object_mut()
        .map(|o| o.entry("hooks").or_insert_with(|| json!({})))
        .and_then(Value::as_object_mut);
    let Some(hooks) = hooks else { return 0 };
    let mut added = 0;
    for event in SESSION_EVENTS {
        let groups = hooks.entry(*event).or_insert_with(|| json!([]));
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        if groups.iter().any(group_is_ours) {
            continue;
        }
        let mut group = json!({
            "hooks": [{ "type": "command", "command": command, "timeout": 5 }]
        });
        if *event == "PostToolUse" {
            group["matcher"] = json!("*");
        }
        groups.push(group);
        added += 1;
    }
    added
}

/// Removes provenance's hook commands, leaving sibling commands alone. Where
/// position matters (Codex keys approvals by event, group and command index),
/// a removed command or group that has later ones after it becomes a no-op
/// `true` command, so the later ones keep their positions and approvals.
pub fn remove_session_hooks(doc: &mut Value, positional: bool) -> usize {
    let Some(hooks) = doc.get_mut("hooks").and_then(Value::as_object_mut) else {
        return 0;
    };
    let mut removed = 0;
    for groups in hooks.values_mut().filter_map(Value::as_array_mut) {
        let count = groups.len();
        let mut keep = vec![true; count];
        for (i, group) in groups.iter_mut().enumerate() {
            let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                continue;
            };
            let owned = handlers.iter().filter(|h| is_ours(h)).count();
            if owned == 0 {
                continue;
            }
            removed += owned;
            if positional {
                // Commands after a removed one keep their index: replace it
                // with a no-op, and drop only trailing ones.
                let last_kept = handlers.iter().rposition(|h| !is_ours(h));
                for (j, h) in handlers.iter_mut().enumerate() {
                    if is_ours(h) && last_kept.is_some_and(|k| j < k) {
                        *h = noop();
                    }
                }
            }
            handlers.retain(|h| !is_ours(h));
            if handlers.is_empty() {
                if positional && i + 1 < count {
                    handlers.push(noop());
                } else {
                    keep[i] = false;
                }
            }
        }
        let mut k = keep.into_iter();
        groups.retain(|_| k.next().unwrap_or(true));
    }
    hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    removed
}

fn noop() -> Value {
    json!({ "type": "command", "command": "true" })
}

/// A hook command written by `install`: `'<path>/provenance' hook <harness>`.
fn is_ours(handler: &Value) -> bool {
    handler["command"].as_str().is_some_and(|c| {
        let Some(rest) = c.strip_prefix('\'') else {
            return false;
        };
        let Some((bin, tail)) = rest.rsplit_once('\'') else {
            return false;
        };
        (bin == "provenance" || bin.ends_with("/provenance"))
            && matches!(tail, " hook claude-code" | " hook codex")
    })
}

fn group_is_ours(group: &Value) -> bool {
    group["hooks"]
        .as_array()
        .is_some_and(|hs| hs.iter().any(is_ours))
}

fn read_json(path: &Path) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(json!({})),
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_json_with_backup(path: &Path, doc: &Value) -> Result<()> {
    if path.exists() {
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S");
        let backup = path.with_extension(format!("json.provenance-backup-{stamp}"));
        std::fs::copy(path, &backup).with_context(|| format!("backing up {}", path.display()))?;
    } else if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Keep the original file's mode (settings can hold credentials); new
    // files are private.
    let mode = std::fs::metadata(path).map(|m| m.permissions()).ok();
    let tmp = path.with_extension("json.provenance-tmp");
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all((serde_json::to_string_pretty(doc)? + "\n").as_bytes())?;
    }
    if let Some(mode) = mode {
        std::fs::set_permissions(&tmp, mode)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn git_global(args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .args(["config", "--global"])
        .args(args)
        .status()
        .context("running git config")?;
    if !status.success() {
        bail!("git config --global {} failed", args.join(" "));
    }
    Ok(())
}

fn git_global_get(key: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["config", "--global", "--get", key])
        .output()
        .ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !v.is_empty()).then_some(v)
}

/// Runs a throwaway config-defined hook to see whether this git supports them.
fn config_hooks_supported() -> bool {
    let dir = std::env::temp_dir().join(format!("provenance-probe-{}", std::process::id()));
    let marker = dir.join("ran");
    let ok = std::fs::create_dir_all(&dir).is_ok()
        && Command::new("git")
            .args(["init", "-q"])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success())
        && Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "hook.probe.event=pre-auto-gc", "-c"])
            .arg(format!("hook.probe.command=touch {}", quote(&marker)))
            .args(["hook", "run", "pre-auto-gc"])
            .output()
            .is_ok()
        && marker.exists();
    let _ = std::fs::remove_dir_all(&dir);
    ok
}

/// Single-quote for sh.
/// The launchd agent that runs `provenance peer pull` while machines are
/// paired, for replies a paired machine can't pass back (macOS only).
pub const PULL_AGENT: &str = "io.github.singular-machines.provenance.pull";

pub fn pull_agent_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{PULL_AGENT}.plist"))
}

pub fn pull_agent_log(home: &Path) -> PathBuf {
    crate::state::root(home).join("pull.log")
}

fn pull_agent_plist(home: &Path, bin: &Path, path: &str, every_secs: u64) -> String {
    let xml = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let state_root = crate::state::root(home);
    let log = pull_agent_log(home);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{PULL_AGENT}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>peer</string><string>pull</string><string>--quiet</string></array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{}</string><key>PROVENANCE_STATE_DIR</key><string>{}</string></dict>
  <key>StartInterval</key><integer>{every_secs}</integer>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        xml(&bin.display().to_string()),
        xml(path),
        xml(&state_root.display().to_string()),
        xml(&log.display().to_string()),
        xml(&log.display().to_string()),
    )
}

/// The PATH the pull agent runs with: `path` (the shell's that ran
/// `peer add`, where `codex` and `t3` were found) and the usual install
/// folders, since launchd gives agents only the system's.
pub fn pull_agent_path_var(home: &Path, path: &str) -> String {
    let mut dirs: Vec<String> = path
        .split(':')
        .filter(|d| !d.is_empty())
        .map(str::to_string)
        .collect();
    for d in [
        home.join(".cargo/bin").display().to_string(),
        home.join(".local/bin").display().to_string(),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
    ] {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs.join(":")
}

/// Writes and loads the pull agent, replacing any earlier one.
pub fn install_pull_agent(home: &Path, bin: &Path, path: &str, every_secs: u64) -> Result<String> {
    install_pull_agent_with(
        home,
        bin,
        path,
        every_secs,
        crate::state::is_overridden(),
        launchctl,
    )
}

fn install_pull_agent_with(
    home: &Path,
    bin: &Path,
    path: &str,
    every_secs: u64,
    state_override: bool,
    mut launch: impl FnMut(&[&str]) -> bool,
) -> Result<String> {
    if state_override {
        return Ok("The macOS reply-collection agent was not installed because PROVENANCE_STATE_DIR is set; run `provenance peer pull` manually to collect replies.".into());
    }
    if !cfg!(target_os = "macos") {
        return Ok(format!(
            "Replies that machine can't pass back are collected by `provenance peer pull`; run it every {every_secs} seconds (cron or a systemd timer) on this machine."
        ));
    }
    let agent = pull_agent_path(home);
    std::fs::create_dir_all(agent.parent().unwrap())?;
    std::fs::create_dir_all(crate::state::root(home))?;
    let plist = pull_agent_plist(home, bin, &pull_agent_path_var(home, path), every_secs);
    std::fs::write(&agent, plist).with_context(|| format!("writing {}", agent.display()))?;
    launch(&["bootout", &format!("{}/{PULL_AGENT}", gui_domain())]);
    if !launch(&["bootstrap", &gui_domain(), &agent.display().to_string()]) {
        bail!("launchctl couldn't load {}", agent.display());
    }
    Ok(format!(
        "Replies that machine can't pass back are collected every {every_secs} seconds by the launchd agent {PULL_AGENT}."
    ))
}

/// Unloads and deletes the pull agent, if there is one.
pub fn remove_pull_agent(home: &Path, dry_run: bool) -> Result<Option<String>> {
    remove_pull_agent_with(home, dry_run, crate::state::is_overridden(), launchctl)
}

fn remove_pull_agent_with(
    home: &Path,
    dry_run: bool,
    state_override: bool,
    mut launch: impl FnMut(&[&str]) -> bool,
) -> Result<Option<String>> {
    if state_override {
        return Ok(Some("The macOS reply-collection agent was not removed because PROVENANCE_STATE_DIR is set; the HOME-based agent and plist were left untouched.".into()));
    }
    let path = pull_agent_path(home);
    if !path.exists() {
        return Ok(None);
    }
    if !dry_run {
        launch(&["bootout", &format!("{}/{PULL_AGENT}", gui_domain())]);
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(Some(format!(
        "launchd: removed the agent that collects replies ({})",
        path.display()
    )))
}

fn gui_domain() -> String {
    // SAFETY: getuid has no preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// Runs launchctl; whether it succeeded. Never run by tests.
fn launchctl(args: &[&str]) -> bool {
    if cfg!(test) {
        return true;
    }
    Command::new("launchctl")
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_override_never_touches_the_home_pull_agent() {
        let home = std::env::temp_dir().join(format!("prov-agent-{}", crate::send::new_id()));
        let agent = pull_agent_path(&home);
        std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
        std::fs::write(&agent, "default agent plist").unwrap();

        let installed = install_pull_agent_with(
            &home,
            Path::new("/bin/provenance"),
            "/usr/bin",
            30,
            true,
            |_| panic!("override must not call launchctl"),
        )
        .unwrap();
        assert!(installed.contains("was not installed because PROVENANCE_STATE_DIR is set"));

        let removed = remove_pull_agent_with(&home, false, true, |_| {
            panic!("override must not call launchctl")
        })
        .unwrap()
        .unwrap();
        assert!(removed.contains("was not removed because PROVENANCE_STATE_DIR is set"));
        assert_eq!(
            std::fs::read_to_string(&agent).unwrap(),
            "default agent plist"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn appends_after_existing_hooks_and_is_idempotent() {
        let mut doc = json!({
            "model": "x",
            "hooks": { "SessionStart": [ { "hooks": [ { "type": "command", "command": "other" } ] } ] }
        });
        assert_eq!(
            add_session_hooks(&mut doc, "'/bin/provenance' hook codex"),
            5
        );
        assert_eq!(
            add_session_hooks(&mut doc, "'/bin/provenance' hook codex"),
            0
        );
        let start = doc["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(
            start[0]["hooks"][0]["command"], "other",
            "existing entry keeps index 0"
        );
        assert_eq!(
            start[1]["hooks"][0]["command"],
            "'/bin/provenance' hook codex"
        );
        assert_eq!(doc["hooks"]["PostToolUse"][0]["matcher"], "*");
        assert_eq!(doc["model"], "x");

        assert_eq!(remove_session_hooks(&mut doc, true), 5);
        assert_eq!(doc["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert!(doc["hooks"].get("Stop").is_none());
    }

    #[test]
    fn uninstall_keeps_later_codex_positions_and_sibling_commands() {
        let ours = "'/bin/provenance' hook codex";
        let mut doc = json!({ "hooks": { "SessionStart": [
            { "hooks": [ { "type": "command", "command": "first" } ] }
        ] } });
        add_session_hooks(&mut doc, ours);
        // Another tool appends after provenance, and a user adds a sibling command.
        doc["hooks"]["SessionStart"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "hooks": [ { "type": "command", "command": "later" } ] }));
        doc["hooks"]["Stop"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "type": "command", "command": "sibling" }));

        let mut codex = doc.clone();
        assert_eq!(remove_session_hooks(&mut codex, true), 5);
        let start = codex["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 3);
        assert_eq!(start[1]["hooks"][0]["command"], "true", "slot kept");
        assert_eq!(start[2]["hooks"][0]["command"], "later", "keeps index 2");
        let stop = codex["hooks"]["Stop"][0]["hooks"].as_array().unwrap();
        assert_eq!(stop[0]["command"], "true", "command slot kept");
        assert_eq!(stop[1]["command"], "sibling", "keeps command index 1");
        assert!(codex["hooks"].get("SessionEnd").is_none());

        let mut claude = doc;
        remove_session_hooks(&mut claude, false);
        let start = claude["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 2, "position doesn't matter for Claude Code");
        assert_eq!(start[1]["hooks"][0]["command"], "later");
        let stop = claude["hooks"]["Stop"][0]["hooks"].as_array().unwrap();
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0]["command"], "sibling");
    }

    #[test]
    fn ownership_needs_the_exact_installed_shape() {
        assert!(is_ours(&json!({ "command": "'/x/provenance' hook codex" })));
        assert!(!is_ours(
            &json!({ "command": "echo provenance hook codex" })
        ));
        assert!(!is_ours(
            &json!({ "command": "'/x/not-provenance' hook codex" })
        ));
        assert!(!is_ours(
            &json!({ "command": "'/x/provenance' hook codex; rm -rf /" })
        ));
    }

    #[test]
    fn rewrite_keeps_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("prov-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("settings.json");
        std::fs::write(&f, "{}").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_json_with_backup(&f, &json!({ "a": 1 })).unwrap();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let fresh = dir.join("new.json");
        write_json_with_backup(&fresh, &json!({})).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pi_extension_is_only_written_over_our_own_regular_file() {
        let dir = std::env::temp_dir().join(format!("prov-piext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("provenance.ts");
        let ours = pi_extension(Path::new("/bin/provenance"));

        assert!(!write_pi_extension(&path, &ours, false).unwrap());
        assert!(
            write_pi_extension(&path, &ours, false).unwrap(),
            "identical copy"
        );
        assert_eq!(pi_extension_owner(&path).unwrap(), Owner::Ours);

        // Someone else's file, including one that mentions the marker later or
        // isn't UTF-8: refused and left untouched.
        for other in [
            b"export default 1;\n".to_vec(),
            format!("x\n{PI_MARKER}\n").into_bytes(),
            vec![0xff, 0xfe, b'\n'],
        ] {
            std::fs::write(&path, &other).unwrap();
            assert!(write_pi_extension(&path, &ours, false).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), other);
        }

        // A symlink, even a dangling one, is never followed or replaced.
        std::fs::remove_file(&path).unwrap();
        let target = dir.join("elsewhere.ts");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(pi_extension_owner(&path).unwrap(), Owner::NotOurs);
        assert!(write_pi_extension(&path, &ours, false).is_err());
        assert!(!target.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pi_extension_is_marked_and_quotes_the_binary() {
        let ext = pi_extension(Path::new("/Users/o'neil/bin/provenance"));
        assert!(ext.starts_with(PI_MARKER));
        assert!(
            ext.contains(r#"const BIN = "/Users/o'neil/bin/provenance";"#),
            "{ext}"
        );
        for event in [
            "session_start",
            "agent_start",
            "tool_execution_end",
            "agent_end",
            "session_shutdown",
        ] {
            assert!(ext.contains(&format!("pi.on(\"{event}\"")), "{event}");
        }
    }

    #[test]
    fn only_a_provenance_mcp_command_is_ours() {
        assert_eq!(classify(None), Registration::Absent);
        let ours =
            json!({"type": "stdio", "command": "/home/u/.cargo/bin/provenance", "args": ["mcp"]});
        assert_eq!(classify(Some(&ours)), Registration::Ours);
        let other = json!({"command": "/unrelated/server", "args": ["mcp"]});
        assert_eq!(
            classify(Some(&other)),
            Registration::Foreign("/unrelated/server".into())
        );
        let extra = json!({"command": "provenance", "args": ["mcp", "--other"]});
        assert!(matches!(classify(Some(&extra)), Registration::Foreign(_)));
        let remote = json!({"type": "http", "url": "https://example.com/mcp"});
        assert_eq!(
            classify(Some(&remote)),
            Registration::Foreign("https://example.com/mcp".into())
        );
    }

    #[test]
    fn quotes_paths_for_sh() {
        assert_eq!(
            quote(Path::new("/Users/o'neil/bin/provenance")),
            r"'/Users/o'\''neil/bin/provenance'"
        );
    }

    #[test]
    fn trailing_owned_commands_are_dropped_not_padded() {
        let mut doc = json!({ "hooks": { "Stop": [ { "hooks": [
            { "type": "command", "command": "user" },
            { "type": "command", "command": "'/b/provenance' hook codex" }
        ] } ] } });
        assert_eq!(remove_session_hooks(&mut doc, true), 1);
        let stop = doc["hooks"]["Stop"][0]["hooks"].as_array().unwrap();
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0]["command"], "user");
    }
}
