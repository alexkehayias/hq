use anyhow::{Context, Result};
use serde_json::Value;
use std::env;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::fs;

use crate::{example_data, init};

/// Label for the window that runs Claude Code in a worktree's Rex session.
const CLAUDE_WINDOW_LABEL: &str = "Claude";

/// Per-worktree Claude settings granting common dev-command permissions so Claude Code
/// doesn't re-prompt for cargo/git/gh/hq/bin commands in each new worktree. Destructive
/// ops stay on the `ask` list. Written to `.claude/settings.local.json`, which is
/// gitignored, so it stays personal and is never committed.
const CLAUDE_SETTINGS_LOCAL: &str = r#"{
  "permissions": {
    "allow": [
      "Bash(cargo build *)",
      "Bash(cargo run *)",
      "Bash(cargo test *)",
      "Bash(cargo check *)",
      "Bash(cargo fmt *)",
      "Bash(cargo clippy *)",
      "Bash(git *)",
      "Bash(gh *)",
      "Bash(hq *)",
      "Bash(./bin/*)",
      "Bash(../bin/biome *)",
      "Bash(sed *)",
      "Bash(rex *)"
    ],
    "ask": [
      "Bash(git reset --hard *)",
      "Bash(git push --force*)",
      "Bash(git branch -D *)",
      "Bash(git clean -f*)",
      "Bash(rm -rf *)"
    ]
  }
}"#;

pub async fn run(
    name: String,
    no_init: bool,
    no_examples: bool,
    base_port: Option<u16>,
) -> Result<()> {
    let worktree_path = format!(".claude/worktrees/{name}");
    let base_port = base_port.unwrap_or(2222);
    // Resolve the project root before chdir-ing into the worktree. Claude Code derives its
    // per-project config dir from the cwd, so this is the project whose memory we share.
    let project_root = fs::canonicalize(".").await?;

    println!("=== Setting up hq development worktree ===");
    println!("Branch: {name}");
    println!("Path:   {worktree_path}");

    // Step 1: Create git worktree
    if Path::new(&worktree_path).exists() {
        println!("  Worktree already exists, skipping git worktree add");
    } else {
        println!("  Creating git worktree...");
        let status = Command::new("git")
            .args(["worktree", "add", &worktree_path, "main", "-b", &name])
            .status()
            .context("Failed to run git worktree add")?;
        if !status.success() {
            anyhow::bail!("git worktree add failed");
        }
        println!("  Created git worktree at {worktree_path}");
    }

    // Step 2: Change to worktree directory
    env::set_current_dir(&worktree_path)
        .with_context(|| format!("Failed to change to {worktree_path}"))?;

    // Step 3: Create storage directories
    fs::create_dir_all(".hq-data/storage").await?;
    println!("  Created base directories under .hq-data/");

    // Step 3b: Write per-worktree Claude settings so Claude Code doesn't re-prompt for
    // common dev commands (cargo, git, gh, hq, bin scripts) in this worktree.
    write_claude_settings().await?;

    // Step 3c: Share the main project's Claude Code memory with this worktree. Claude Code
    // names its project dirs after the cwd, so a worktree would otherwise get a separate
    // memory directory from the main checkout.
    let worktree_dir = fs::canonicalize(".").await?;
    link_claude_memory(&project_root, &worktree_dir).await?;

    // Get Tailscale IPv4 address for HQ_HOST, falling back to localhost
    let host = Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
        .ok()
        .and_then(|output| {
            if output.status.success() {
                String::from_utf8(output.stdout)
                    .ok()
                    .map(|s| s.trim().to_string())
            } else {
                None
            }
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string());

    // Step 4: Pick port and write custom zsh config
    let port = pick_port(&host, base_port);
    println!("  Picked port {port}");

    let zsh_config_dir = ".hq-data";
    fs::create_dir_all(zsh_config_dir).await?;
    let zshrc_path = format!("{zsh_config_dir}/.zshrc");
    fs::write(&zshrc_path, worktree_zshrc(port, &host)).await?;
    println!("  Wrote .hq-data/.zshrc with worktree env vars");

    // Step 5: Set env vars for child processes
    // SAFETY: setting HQ_STORAGE_PATH before spawning init/example-data.
    // This is called early in the process, no other threads read this env var.
    unsafe { env::set_var("HQ_STORAGE_PATH", ".hq-data") };

    // Step 6: Run init
    if !no_init {
        println!("\n--- Running init ---");
        init::run(
            init::InitOptions {
                db: true,
                index: true,
                notes: false,
                skills: true,
                workspace: true,
            },
            ".hq-data/db",
            ".hq-data/index",
            ".hq-data/notes",
        )
        .await?;
    }

    // Step 7: Load example data
    if !no_examples {
        println!("\n--- Loading example data ---");
        example_data::run(".hq-data/notes", ".hq-data/index", ".hq-data/db").await?;
    }

    // Step 8: Ensure the Rex server is running (start a background server if needed)
    println!("\n--- Starting Rex ---");
    ensure_rex_server()?;

    // Step 9: Find an existing session for this worktree, or create a new one.
    // Reusing prevents duplicate sessions when re-running `hq develop <name>` on an
    // existing worktree. Sessions are labeled with the branch name.
    let worktree_abs = worktree_dir.to_string_lossy().to_string();
    let session_id = match find_session_by_label(&name)? {
        Some(session_id) => {
            println!("  Reusing existing Rex session '{name}'");
            ensure_session_has_window(&session_id, &worktree_abs, port, &host)?;
            session_id
        }
        None => {
            println!("  Creating Rex session '{name}' for {worktree_abs}...");
            create_rex_session(&name, &worktree_abs, port, &host)?
        }
    };

    // Step 10: Show the session in the Rex app. This is a client action, so it needs
    // Remote Control enabled; fall back to telling the user which session to open.
    println!("\n=== Setup complete ===");
    if select_rex_session(&session_id).is_ok() {
        println!("  Switched the Rex app to session '{name}'");
    } else {
        println!("  Open session '{name}' from the Rex app");
        println!("  (enable Remote Control in Rex settings to switch automatically)");
    }

    Ok(())
}

/// The zsh config written to `.hq-data/.zshrc` for a worktree. It sources the
/// user's zsh config (API keys included), exports the worktree env vars, and
/// fills in placeholders for vars the server requires at startup so a fresh
/// worktree can boot even when the user's config omits them.
fn worktree_zshrc(port: u16, host: &str) -> String {
    format!(
        "# hq worktree zsh configuration\n\
         # Sources the user's config first, then overrides with worktree env vars.\n\
         \n\
         # Source user's global zsh config (sourced for all zsh invocations)\n\
         if [ -f \"$HOME/.zshenv\" ]; then\n\
         \x20  source \"$HOME/.zshenv\"\n\
         fi\n\
         \n\
         # Source user's interactive zsh config\n\
         if [ -f \"$HOME/.zshrc\" ]; then\n\
         \x20  source \"$HOME/.zshrc\"\n\
         fi\n\
         \n\
         # Override with worktree-specific env vars (set after user config)\n\
         export HQ_STORAGE_PATH=.hq-data\n\
         export HQ_PORT={port}\n\
         export HQ_HOST={host}\n\
         \n\
         # Placeholders for vars the server requires at startup. Real values from\n\
         # the user's config above are kept; these only fill in gaps.\n\
         export HQ_NOTES_DEPLOY_KEY_PATH=\"${{HQ_NOTES_DEPLOY_KEY_PATH:-placeholder}}\"\n\
         export HQ_VAPID_KEY_PATH=\"${{HQ_VAPID_KEY_PATH:-placeholder}}\"\n\
         export HQ_GMAIL_CLIENT_ID=\"${{HQ_GMAIL_CLIENT_ID:-placeholder}}\"\n\
         export HQ_GMAIL_CLIENT_SECRET=\"${{HQ_GMAIL_CLIENT_SECRET:-placeholder}}\"\n\
         export HQ_KAGI_API_KEY=\"${{HQ_KAGI_API_KEY:-placeholder}}\"\n"
    )
}

/// Ensure a Rex server is running. `rex server status` tells us whether one is already
/// accepting connections; otherwise `rex server start` launches a persistent detached
/// server, and we poll until it answers (up to 5s).
fn ensure_rex_server() -> Result<()> {
    if rex_server_running()? {
        return Ok(());
    }

    println!("  rex server not running, starting background server...");
    let status = Command::new("rex")
        .args(["server", "start"])
        .status()
        .context("Failed to run `rex server start` — is rex installed?")?;
    if !status.success() {
        anyhow::bail!("rex server start failed");
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        if rex_server_running()? {
            println!("  rex server is ready");
            return Ok(());
        }
    }
    anyhow::bail!("rex server did not become ready within 5s")
}

/// Check whether a Rex server answers at the configured endpoint. `--autostart=false`
/// keeps the check from spawning a server as a side effect.
fn rex_server_running() -> Result<bool> {
    let output = Command::new("rex")
        .args(["--autostart=false", "server", "status", "--json"])
        .output()
        .context("Failed to run `rex server status` — is rex installed?")?;
    Ok(output.status.success())
}

/// Find an existing Rex session labeled `label`. `hq develop` labels the session after the
/// worktree, so re-running it on an existing worktree reuses that session instead of
/// creating a duplicate.
fn find_session_by_label(label: &str) -> Result<Option<String>> {
    let output = Command::new("rex")
        .args(["session", "ls", "--json"])
        .output()
        .context("Failed to run `rex session ls`")?;
    if !output.status.success() {
        return Ok(None);
    }
    let json: Value = serde_json::from_slice(&output.stdout)
        .context("Failed to parse `rex session ls` output as JSON")?;
    let sessions = json
        .get("sessions")
        .and_then(|s| s.as_array())
        .context("session list response missing sessions array")?;

    Ok(sessions
        .iter()
        .find(|s| s.get("label").and_then(|l| l.as_str()) == Some(label))
        .and_then(|s| s.get("session_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string))
}

/// Start Claude Code in an existing session when all of its windows have closed (for
/// example because Claude Code exited). A session with a live window is left untouched so
/// re-running `hq develop` doesn't launch a second Claude Code. The terminal runs an
/// interactive shell with ZDOTDIR pointed at `.hq-data/`, so `.hq-data/.zshrc` sources the
/// user's zsh config (API keys included) and exports the worktree env.
fn ensure_session_has_window(
    session_id: &str,
    worktree_abs: &str,
    port: u16,
    host: &str,
) -> Result<()> {
    let output = Command::new("rex")
        .args(["session", "inspect", session_id, "--json"])
        .output()
        .with_context(|| format!("Failed to run `rex session inspect {session_id}`"))?;
    if !output.status.success() {
        anyhow::bail!("rex session inspect failed");
    }
    let json: Value = serde_json::from_slice(&output.stdout)
        .context("Failed to parse `rex session inspect` output as JSON")?;
    let has_windows = json
        .get("windows")
        .and_then(|w| w.as_array())
        .is_some_and(|w| !w.is_empty());
    if has_windows {
        return Ok(());
    }

    println!("  Session has no windows; starting Claude Code...");
    let zdotdir = format!("{worktree_abs}/.hq-data");
    let output = Command::new("rex")
        .args([
            "window",
            "new",
            CLAUDE_WINDOW_LABEL,
            "-s",
            session_id,
            "-c",
            worktree_abs,
            "--interactive",
        ])
        .arg("--env")
        .arg(format!("ZDOTDIR={zdotdir}"))
        .arg("--env")
        .arg("HQ_STORAGE_PATH=.hq-data")
        .arg("--env")
        .arg(format!("HQ_PORT={port}"))
        .arg("--env")
        .arg(format!("HQ_HOST={host}"))
        .args(["--json", "--", "claude"])
        .output()
        .context("Failed to run `rex window new`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("rex window new failed: {stderr}");
    }
    Ok(())
}

/// Create a Rex session labeled `name`, running Claude Code in its first window. The
/// terminal runs an interactive shell with ZDOTDIR pointed at `.hq-data/`, so
/// `.hq-data/.zshrc` sources the user's zsh config (API keys included) and exports the
/// worktree env. Returns the session ID.
fn create_rex_session(name: &str, worktree_abs: &str, port: u16, host: &str) -> Result<String> {
    let zdotdir = format!("{worktree_abs}/.hq-data");
    let output = Command::new("rex")
        .args([
            "new",
            name,
            "-c",
            worktree_abs,
            "--window",
            CLAUDE_WINDOW_LABEL,
            "--interactive",
        ])
        .arg("--env")
        .arg(format!("ZDOTDIR={zdotdir}"))
        .arg("--env")
        .arg("HQ_STORAGE_PATH=.hq-data")
        .arg("--env")
        .arg(format!("HQ_PORT={port}"))
        .arg("--env")
        .arg(format!("HQ_HOST={host}"))
        .args(["--json", "--", "claude"])
        .output()
        .context("Failed to run `rex new` — is rex installed?")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("rex new failed: {stderr}");
    }
    let json: Value = serde_json::from_slice(&output.stdout)
        .context("Failed to parse `rex new` output as JSON")?;
    json.get("session_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .context("rex new response missing session_id")
}

/// Ask the connected Rex app to switch to `session_id`. This is a client action, so it only
/// works when Remote Control is enabled and exactly one app is connected; the caller treats
/// failure as non-fatal and tells the user to open the session manually.
fn select_rex_session(session_id: &str) -> Result<()> {
    let output = Command::new("rex")
        .args(["do", "session.select", &format!("session_id={session_id}")])
        .output()
        .context("Failed to run `rex do session.select`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("{}", stderr.trim());
    }
    Ok(())
}

/// Point this worktree's Claude Code memory directory at `project_root`'s, so memories
/// written in one worktree are visible in every other worktree and the main checkout.
///
/// Claude Code derives its per-project directory from the cwd (`~/.claude/projects/` plus
/// the cwd with every non-alphanumeric character replaced by `-`) and has no setting to
/// override just the `memory/` subdirectory, so we symlink it explicitly.
async fn link_claude_memory(project_root: &Path, worktree_dir: &Path) -> Result<()> {
    let home = env::var_os("HOME").context("HOME is not set; cannot locate ~/.claude")?;
    let projects_dir = Path::new(&home).join(".claude").join("projects");

    let source_memory = projects_dir
        .join(encode_project_dir(project_root))
        .join("memory");
    let worktree_project = projects_dir.join(encode_project_dir(worktree_dir));
    let link = worktree_project.join("memory");

    fs::create_dir_all(&source_memory).await?;
    fs::create_dir_all(&worktree_project).await?;

    match fs::symlink_metadata(&link).await {
        Ok(meta) if meta.file_type().is_symlink() => {
            if fs::read_link(&link).await? == source_memory {
                println!(
                    "  Claude memory already linked to {}",
                    source_memory.display()
                );
                return Ok(());
            }
            fs::remove_file(&link).await?;
        }
        Ok(_) => {
            println!(
                "  warning: {} exists and is not a symlink; leaving Claude memory unlinked",
                link.display()
            );
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("Failed to inspect Claude memory link"),
    }

    fs::symlink(&source_memory, &link).await?;
    println!(
        "  Linked Claude memory {} -> {}",
        link.display(),
        source_memory.display()
    );
    Ok(())
}

/// Encode a project path the way Claude Code names `~/.claude/projects/<name>` dirs:
/// every character outside `[a-zA-Z0-9]` becomes `-`.
fn encode_project_dir(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Write `.claude/settings.local.json` (gitignored) with the per-worktree dev-command
/// allowlist so Claude Code starts each worktree session without re-prompting.
async fn write_claude_settings() -> Result<()> {
    fs::create_dir_all(".claude").await?;
    fs::write(".claude/settings.local.json", CLAUDE_SETTINGS_LOCAL).await?;
    println!("  Wrote .claude/settings.local.json with dev-command permissions");
    Ok(())
}

fn pick_port(host: &str, base: u16) -> u16 {
    for port in base..=u16::MAX {
        // Probe by binding on the same interface the server will use. A connect() against
        // 127.0.0.1 misses servers bound only to the tailnet IP, returning an already-taken
        // port (AddrInUse later). Binding fails with AddrInUse iff the port is taken here.
        if std::net::TcpListener::bind((host, port)).is_ok() {
            return port;
        }
    }
    panic!("No available TCP ports found starting from {base} on {host}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_project_dir_matches_claude_code() {
        assert_eq!(encode_project_dir(Path::new("/repo/hq")), "-repo-hq");
        assert_eq!(
            encode_project_dir(Path::new("/repo/hq/.claude/worktrees/foo")),
            "-repo-hq--claude-worktrees-foo"
        );
    }

    #[test]
    fn test_pick_port_returns_valid_port() {
        // Use a very high base port that's almost certainly free
        let port = pick_port("127.0.0.1", u16::MAX - 10);
        assert!(port >= u16::MAX - 10, "port should be >= base");
    }

    #[test]
    fn test_pick_port_default_base() {
        let port = pick_port("127.0.0.1", 2222);
        assert!(port >= 2222, "port should be >= default base");
    }

    #[test]
    fn test_worktree_zshrc_sets_required_env_defaults() {
        let zshrc = worktree_zshrc(2345, "100.64.0.1");
        assert!(zshrc.contains("export HQ_STORAGE_PATH=.hq-data"));
        assert!(zshrc.contains("export HQ_PORT=2345"));
        assert!(zshrc.contains("export HQ_HOST=100.64.0.1"));
        for var in [
            "HQ_NOTES_DEPLOY_KEY_PATH",
            "HQ_VAPID_KEY_PATH",
            "HQ_GMAIL_CLIENT_ID",
            "HQ_GMAIL_CLIENT_SECRET",
            "HQ_KAGI_API_KEY",
        ] {
            let line = format!("export {var}=\"${{{var}:-placeholder}}\"");
            assert!(
                zshrc.contains(&line),
                "zshrc should default {var} when unset, got:\n{zshrc}"
            );
        }
    }
}
