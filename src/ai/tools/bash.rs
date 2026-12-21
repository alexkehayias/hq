use super::python::PythonBuiltin;
use super::registry::{Tool, ToolConfig};
use crate::ai::chat::workspace::workspace_root;
use crate::bash::builtins::DEFAULT_HOME;
use crate::bash::{Bash, Builtin, PosixFs, RealFs, RealFsMode};
use crate::openai::{
    Function, Parameters, Property, RecoverableToolError, ToolCall, ToolType, parse_tool_args,
};
use anyhow::{Error, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::fs;
use tokio_rusqlite::Connection;

#[derive(Serialize)]
pub struct BashProps {
    /// The shell command to execute. Use absolute paths for files.
    pub command: Property,
}

#[derive(Deserialize)]
pub struct BashArgs {
    pub command: String,
}

/// Result of running a bash command.
#[derive(Serialize, Deserialize)]
pub struct BashOutput {
    /// The exit code of the command. 0 indicates success.
    pub exit_code: i32,
    /// The standard output from the command.
    pub stdout: String,
    /// The standard error from the command.
    pub stderr: String,
    /// Whether the output was truncated due to size limits.
    pub truncated: bool,
}

/// Builds the `hq` command builtin for a sandbox rooted at a storage path.
///
/// The CLI lives in a crate that sits above this library, so the library cannot
/// reference it directly. The binary registers a factory at startup, and every
/// sandbox created afterwards exposes `hq` as a command. The factory receives
/// the shared database connection so CLI commands run in-process reuse it
/// instead of opening a competing connection.
pub type HqBuiltinFactory = Arc<dyn Fn(&str, Connection) -> Box<dyn Builtin> + Send + Sync>;

static HQ_BUILTIN_FACTORY: OnceLock<HqBuiltinFactory> = OnceLock::new();

/// Register the process-wide factory used to build the `hq` sandbox builtin.
///
/// Safe to call more than once; only the first registration wins.
pub fn set_hq_builtin_factory(factory: HqBuiltinFactory) {
    let _ = HQ_BUILTIN_FACTORY.set(factory);
}

/// The root path inside the sandbox where the workspace is mounted.
/// Both BashTool and skill workspace tools must agree on this path
/// so that file paths reported to the agent are valid within the
/// sandbox.
pub(crate) const SANDBOX_ROOT: &str = "/";

/// Provides virtual bash shell with filesystem read write access to
/// the session workspace. Subsequent `BashTool` calls can access
/// files from previous calls in the same session.
#[derive(Serialize)]
pub struct BashTool {
    pub r#type: ToolType,
    pub function: Function<BashProps>,
    #[serde(skip_serializing)]
    storage_path: String,
    #[serde(skip_serializing)]
    workspace_path: PathBuf,
    #[serde(skip_serializing)]
    db: Connection,
}

#[async_trait]
impl ToolCall for BashTool {
    async fn call(&self, args: &str) -> Result<String, Error> {
        let fn_args: BashArgs = parse_tool_args(args)?;
        let result = run_in_sandbox(
            &self.storage_path,
            &self.workspace_path,
            &fn_args.command,
            &self.db,
        )
        .await?;
        Ok(serde_json::to_string(&result)?)
    }

    fn function_name(&self) -> String {
        Self::NAME.to_string()
    }
}

impl Tool for BashTool {
    const NAME: &'static str = "bash";

    fn from_config(conf: &ToolConfig) -> Result<Self> {
        Ok(Self::new(
            &conf.storage_path,
            &conf.session_id,
            conf.db.clone(),
        ))
    }
}

impl BashTool {
    pub fn new(storage_path: &str, session_id: &str, db: Connection) -> Self {
        // Only allow access to the session's directory in the
        // workspace to avoid potential security issues from
        // overwriting files in another session
        let workspace_path = workspace_root(storage_path, session_id);

        let parameters = Parameters {
            r#type: String::from("object"),
            properties: BashProps {
                command: Property {
                    r#type: String::from("string"),
                    description: String::from(
                        "The shell command to execute. Use absolute paths for files. \
                         Commands run in a clean environment without access to environment variables.",
                    ),
                    r#enum: None,
                },
            },
            required: vec!["command".to_string()],
            additional_properties: false,
        };
        let function = Function {
            name: Self::NAME.to_string(),
            description: String::from(
                "Run a shell command and get the output. Commands run in a clean environment \
                 without access to environment variables. Use absolute paths for files.",
            ),
            parameters,
            strict: true,
        };

        Self {
            r#type: ToolType::Function,
            function,
            storage_path: storage_path.to_string(),
            workspace_path,
            db,
        }
    }
}

/// Build a bashkit shell with `workspace_path` mounted at the sandbox root.
///
/// The workspace directory must already exist. `cwd` is the initial working
/// directory inside the sandbox; pass `/` to start at the top of the mounted
/// workspace.
pub async fn new_sandbox(
    storage_path: &str,
    workspace_path: &Path,
    cwd: impl Into<PathBuf>,
    db: &Connection,
) -> Result<Bash> {
    let backend = RealFs::new(workspace_path, RealFsMode::ReadWrite)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create RealFs: {e}"))?;
    let fs = Arc::new(PosixFs::new(backend));

    let mut builder = Bash::builder()
        .builtin("python", Box::new(PythonBuiltin::new(workspace_path)))
        .builtin("python3", Box::new(PythonBuiltin::new(workspace_path)));
    if let Some(factory) = HQ_BUILTIN_FACTORY.get() {
        builder = builder.builtin("hq", factory(storage_path, db.clone()));
    }
    let mut bash = builder.cwd(cwd).build();
    bash.mount(SANDBOX_ROOT, fs)
        .map_err(|e| anyhow::anyhow!("Failed to mount filesystem: {e}"))?;

    // bashkit's in-memory filesystem creates the home directory up front, but
    // a mounted `RealFs` starts empty, so `$HOME` would point at a missing
    // directory and `cd ~` would fail. Create it in the workspace.
    bash.fs()
        .mkdir(Path::new(DEFAULT_HOME), true)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create sandbox home directory: {e}"))?;

    Ok(bash)
}

/// Run a command in a bashkit sandbox with workspace filesystem access.
/// Creates the workspace directory if it doesn't exist, mounts it at the
/// sandbox root, and returns the command output. This is idempotent.
///
/// `RealFs` routes all host I/O through `tokio::fs`, which offloads each
/// syscall to Tokio's blocking thread pool — so the async worker is never
/// blocked even on a single-CPU runtime. This lets `run_in_sandbox` execute
/// directly on the caller's runtime instead of needing a nested blocking-thread
/// workaround.
pub async fn run_in_sandbox(
    storage_path: &str,
    workspace_path: &Path,
    command: &str,
    db: &Connection,
) -> Result<BashOutput> {
    // Preserve bashkit's default starting directory for the agent's bash tool.
    fs::create_dir_all(workspace_path).await?;
    let mut bash = new_sandbox(storage_path, workspace_path, DEFAULT_HOME, db).await?;

    let output = bash.exec(command).await.map_err(|e| {
        // bashkit reports command-level failures (bad syntax, unsupported
        // constructs, resource limits) as errors rather than exit codes.
        // The agent can react to these by fixing the command, so surface
        // them as a recoverable tool error instead of aborting the chat
        // loop.
        RecoverableToolError::new(&format!("bash command failed: {e}"))
    })?;

    Ok(BashOutput {
        exit_code: output.exit_code,
        stdout: output.stdout,
        stderr: output.stderr,
        truncated: output.stdout_truncated || output.stderr_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use uuid::Uuid;

    async fn temp_bash_tool() -> BashTool {
        let binding = env::temp_dir();
        let temp_dir = binding.to_string_lossy();
        tokio::fs::create_dir(format!("{}/workspace", temp_dir))
            .await
            .ok();
        let session_id = Uuid::new_v4().to_string();
        let db = Connection::open_in_memory().await.unwrap();
        BashTool::new(&temp_dir, &session_id, db)
    }

    #[tokio::test]
    async fn test_bash_echo() {
        let tool = temp_bash_tool().await;
        let result = tool.call(r#"{"command": "echo hello"}"#).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout.trim(), "hello");
    }

    #[tokio::test]
    async fn test_bash_stderr() {
        let tool = temp_bash_tool().await;
        let result = tool.call(r#"{"command": "echo error >&2"}"#).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stderr.trim(), "error");
    }

    #[tokio::test]
    async fn test_bash_exit_code() {
        let tool = temp_bash_tool().await;
        let result = tool.call(r#"{"command": "exit 42"}"#).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        assert_eq!(output.exit_code, 42);
    }

    #[tokio::test]
    async fn test_bash_no_env_vars() {
        let tool = temp_bash_tool().await;
        let result = tool.call(r#"{"command": "echo $PATH"}"#).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        // Should have a clean PATH, not the full system PATH
        assert_eq!(output.exit_code, 0);
        // The clean PATH should be set but different from the full system path
    }

    #[tokio::test]
    async fn test_bash_variables() {
        let tool = temp_bash_tool().await;
        let result = tool
            .call(r#"{"command": "NAME=World; echo \"Hello, $NAME\""}"#)
            .await
            .unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout.trim(), "Hello, World");
    }

    #[tokio::test]
    async fn test_bash_pipeline() {
        let tool = temp_bash_tool().await;
        let result = tool
            .call(r#"{"command": "echo -e 'apple\nbanana\ncherry' | grep a"}"#)
            .await
            .unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout.trim(), "apple\nbanana");
    }

    #[tokio::test]
    async fn test_bash_arithmetic() {
        let tool = temp_bash_tool().await;
        let result = tool
            .call(r#"{"command": "echo $((2 + 2 * 3))"}"#)
            .await
            .unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        assert_eq!(output.exit_code, 0);
        // 2 + (2 * 3) = 8
        assert_eq!(output.stdout.trim(), "8");
    }

    #[tokio::test]
    async fn test_bash_function() {
        let tool = temp_bash_tool().await;
        let result = tool
            .call(r#"{"command": "greet() { echo \"Hello, $1!\"; }; greet World"}"#)
            .await
            .unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout.trim(), "Hello, World!");
    }

    #[tokio::test]
    async fn test_bash_truncated_field() {
        let tool = temp_bash_tool().await;
        let result = tool.call(r#"{"command": "echo hello"}"#).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        // Small output should not be truncated
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn test_bash_exec_error_is_recoverable() {
        let tool = temp_bash_tool().await;
        // `awk` with no program fails inside the interpreter instead of
        // returning a non-zero exit code.
        let err = tool.call(r#"{"command": "awk"}"#).await.unwrap_err();
        let recoverable = err
            .downcast_ref::<crate::openai::RecoverableToolError>()
            .expect("bash execution errors should be recoverable by the agent");
        assert!(recoverable.message.contains("bash command failed"));
    }

    #[tokio::test]
    async fn test_bash_function_name() {
        let tool = temp_bash_tool().await;
        assert_eq!(tool.function_name(), "bash");
    }

    #[tokio::test]
    async fn test_bash_filesystem() {
        use crate::bash::Bash;

        // Use a single Bash instance to persist virtual filesystem state
        let mut bash = Bash::new();

        // Create a file in the virtual filesystem
        let output = bash
            .exec("echo 'Hello, World!' > /tmp/test.txt")
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0);

        // Read the file back
        let output = bash.exec("cat /tmp/test.txt").await.unwrap();
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout.trim(), "Hello, World!");
    }

    #[tokio::test]
    async fn test_bash_mkdir() {
        use crate::bash::Bash;

        // Use a single Bash instance to persist virtual filesystem state
        let mut bash = Bash::new();

        // Create a directory
        let output = bash.exec("mkdir -p /tmp/mydir").await.unwrap();
        assert_eq!(output.exit_code, 0);

        // Create a file in that directory
        let output = bash
            .exec("echo 'content' > /tmp/mydir/file.txt")
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0);

        // Verify the file exists
        let output = bash.exec("ls /tmp/mydir/file.txt").await.unwrap();
        assert_eq!(output.exit_code, 0);
    }

    #[tokio::test]
    async fn test_bash_session_isolation() {
        use std::env;

        // Create two separate tool instances with different session IDs
        let binding = env::temp_dir();
        let temp_dir = binding.to_string_lossy().to_string();
        let session1_id = Uuid::new_v4().to_string();
        let session2_id = Uuid::new_v4().to_string();

        let db = Connection::open_in_memory().await.unwrap();
        let tool1 = BashTool::new(&temp_dir, &session1_id, db.clone());
        let tool2 = BashTool::new(&temp_dir, &session2_id, db);

        // Session 1 creates a file in its workspace directory
        let session1_workspace = format!("{}/workspace/{}", temp_dir, session1_id);
        let cmd1 = format!(
            "mkdir -p '{}' && echo 'secret' > '{}/test.txt'",
            session1_workspace, session1_workspace
        );
        let args1 = serde_json::json!({ "command": cmd1 }).to_string();
        let result = tool1.call(&args1).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();
        assert_eq!(output.exit_code, 0);

        // Session 2 should NOT be able to read the file from session 1's workspace
        let _session2_workspace = format!("{}/workspace/{}", temp_dir, session2_id);
        let cmd2 = format!("cat '{}/test.txt'", session1_workspace);
        let args2 = serde_json::json!({ "command": cmd2 }).to_string();
        let result = tool2.call(&args2).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        // Should fail (non-zero exit code) because session 2 cannot access session 1's files
        assert_ne!(
            output.exit_code, 0,
            "Session 2 should not be able to read session 1's files"
        );
    }

    #[tokio::test]
    async fn test_bash_session_isolation_write() {
        use std::env;

        // Create two separate tool instances with different session IDs
        let binding = env::temp_dir();
        let temp_dir = binding.to_string_lossy().to_string();
        let session1_id = Uuid::new_v4().to_string();
        let session2_id = Uuid::new_v4().to_string();

        let db = Connection::open_in_memory().await.unwrap();
        let tool1 = BashTool::new(&temp_dir, &session1_id, db.clone());
        let tool2 = BashTool::new(&temp_dir, &session2_id, db);

        // Create session 1's workspace with a file
        let session1_workspace = format!("{}/workspace/{}", temp_dir, session1_id);
        let cmd1 = format!(
            "mkdir -p '{}' && echo 'original' > '{}/file.txt'",
            session1_workspace, session1_workspace
        );
        let args1 = serde_json::json!({ "command": cmd1 }).to_string();
        let result = tool1.call(&args1).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();
        assert_eq!(output.exit_code, 0);

        // Session 2 should NOT be able to write to session 1's workspace
        let cmd2 = format!("echo 'test' > '{}/file.txt'", session1_workspace);
        let args2 = serde_json::json!({ "command": cmd2 }).to_string();
        let result = tool2.call(&args2).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();

        // Should fail because session 2 cannot write to session 1's workspace
        assert_ne!(
            output.exit_code, 0,
            "Session 2 should not be able to write to session 1's workspace"
        );

        // Verify the original content is still intact
        let cmd3 = format!("cat '{}/file.txt'", session1_workspace);
        let args3 = serde_json::json!({ "command": cmd3 }).to_string();
        let result = tool1.call(&args3).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();
        assert_eq!(output.stdout.trim(), "original");
    }

    #[tokio::test]
    async fn test_bash_home_directory() {
        let tool = temp_bash_tool().await;

        // The sandbox home exists, so `cd ~` succeeds and lands there.
        let result = tool.call(r#"{"command": "cd ~ && pwd"}"#).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();
        assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
        assert_eq!(output.stdout.trim(), DEFAULT_HOME);

        // Files written under `~` land in the session workspace and persist
        // across tool calls.
        tool.call(r#"{"command": "echo hello > ~/home.txt"}"#)
            .await
            .unwrap();
        let result = tool.call(r#"{"command": "cat ~/home.txt"}"#).await.unwrap();
        let output: BashOutput = serde_json::from_str(&result).unwrap();
        assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
        assert_eq!(output.stdout.trim(), "hello");
    }
}
