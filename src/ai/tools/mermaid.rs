use std::path::PathBuf;

use super::registry::{Tool, ToolConfig};
use crate::ai::chat::models::is_valid_session_id;
use crate::ai::chat::workspace::workspace_root;
use crate::openai::{
    Function, Parameters, Property, RecoverableToolError, ToolCall, ToolType, parse_tool_args,
};
use anyhow::{Error, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize)]
pub struct MermaidProps {
    pub diagram: Property,
}

#[derive(Deserialize)]
pub struct MermaidArgs {
    pub diagram: String,
}

/// Where the rendered SVG landed, and how to show it in a reply.
#[derive(Serialize, Deserialize)]
pub struct MermaidOutput {
    /// Path relative to the session workspace, e.g. `files/mermaid-<id>.svg`.
    pub path: String,
    /// URL the chat UI can load the SVG from.
    pub url: String,
}

/// Renders a Mermaid diagram to SVG with `mmdr` and saves it in the session
/// workspace, where the chat UI can serve it as an image.
#[derive(Serialize)]
pub struct MermaidTool {
    pub r#type: ToolType,
    pub function: Function<MermaidProps>,
    #[serde(skip_serializing)]
    workspace_path: PathBuf,
    /// The workspace id used to build the serving URL.
    #[serde(skip_serializing)]
    workspace_id: String,
}

#[async_trait]
impl ToolCall for MermaidTool {
    async fn call(&self, args: &str) -> Result<String, Error> {
        let fn_args: MermaidArgs = parse_tool_args(args)?;

        // Rendering is CPU-bound, so keep it off the async runtime's workers.
        // Models sometimes include a markdown fence despite the description.
        let diagram = strip_fence(&fn_args.diagram).to_string();
        let svg = tokio::task::spawn_blocking(move || mermaid_rs_renderer::render(&diagram))
            .await
            .map_err(|e| RecoverableToolError::new(&format!("Mermaid renderer failed: {e}")))?
            .map_err(|e| {
                RecoverableToolError::new(&format!("Failed to render Mermaid diagram: {e}"))
            })?;

        // Write into the workspace's `files/` directory, which the files API
        // already serves as images.
        let filename = format!("mermaid-{}.svg", Uuid::new_v4());
        let files_dir = self.workspace_path.join("files");
        tokio::fs::create_dir_all(&files_dir).await?;
        tokio::fs::write(files_dir.join(&filename), svg).await?;

        let url = format!("/api/files/{}/{}", self.workspace_id, filename);
        let output = MermaidOutput {
            path: format!("files/{filename}"),
            url,
        };

        Ok(serde_json::to_string(&output)?)
    }

    fn function_name(&self) -> String {
        Self::NAME.to_string()
    }
}

impl Tool for MermaidTool {
    const NAME: &'static str = "render_mermaid";

    fn from_config(conf: &ToolConfig) -> Result<Self> {
        // The id becomes a path segment and a URL segment, so it must be safe.
        if !is_valid_session_id(&conf.session_id) {
            anyhow::bail!("render_mermaid requires a valid session id");
        }
        Ok(Self::new(&conf.storage_path, &conf.session_id))
    }
}

impl MermaidTool {
    pub fn new(storage_path: &str, workspace_id: &str) -> Self {
        let function = Function {
            name: Self::NAME.to_string(),
            description: String::from(
                "Render a chart or diagram from Mermaid source to an SVG image in the session \
                 workspace. Use this whenever a flowchart, sequence diagram, class diagram, state \
                 diagram, chart, or graph would help explain something. Pass the Mermaid source as \
                 `diagram` (without a ```mermaid fence). Returns the workspace path and a URL. \
                 Include the diagram in your reply as a markdown image: `![Diagram](<url>)`, \
                 substituting the returned `url`.",
            ),
            parameters: Parameters {
                r#type: String::from("object"),
                properties: MermaidProps {
                    diagram: Property {
                        r#type: String::from("string"),
                        description: String::from(
                            "The Mermaid diagram source, e.g. \"flowchart LR\\n  A[Start] --> B[Done]\". \
                             Do not wrap it in a markdown code fence.",
                        ),
                        r#enum: None,
                    },
                },
                required: vec![String::from("diagram")],
                additional_properties: false,
            },
            strict: true,
        };
        Self {
            r#type: ToolType::Function,
            function,
            workspace_path: workspace_root(storage_path, workspace_id),
            workspace_id: workspace_id.to_string(),
        }
    }
}

/// Strip an optional markdown code fence around the diagram. Models often
/// include one despite the tool description.
fn strip_fence(source: &str) -> &str {
    let source = source.trim();
    let Some(rest) = source.strip_prefix("```") else {
        return source;
    };
    // Drop the rest of the opening line (the language tag, usually `mermaid`).
    let Some((_, body)) = rest.split_once('\n') else {
        return source;
    };
    let body = body.trim_end();
    body.strip_suffix("```").map_or(body, str::trim)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_tool() -> (MermaidTool, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let workspace_id = Uuid::new_v4().to_string();
        let tool = MermaidTool::new(dir.path().to_str().unwrap(), &workspace_id);
        (tool, dir)
    }

    #[tokio::test]
    async fn renders_svg_into_the_workspace() {
        let (tool, _dir) = temp_tool();
        let result = tool
            .call(r#"{"diagram": "flowchart LR\n  A[Start] --> B[Done]"}"#)
            .await
            .unwrap();

        let output: MermaidOutput = serde_json::from_str(&result).unwrap();
        assert!(output.path.starts_with("files/mermaid-"));
        assert!(output.path.ends_with(".svg"));
        assert!(output.url.starts_with("/api/files/"));
        assert!(output.url.ends_with(".svg"));

        let svg = std::fs::read_to_string(tool.workspace_path.join(&output.path)).unwrap();
        assert!(svg.contains("<svg"));
    }

    #[tokio::test]
    async fn accepts_a_fenced_diagram() {
        let (tool, _dir) = temp_tool();
        let result = tool
            .call(r#"{"diagram": "```mermaid\nflowchart LR\n  A --> B\n```"}"#)
            .await
            .unwrap();

        let output: MermaidOutput = serde_json::from_str(&result).unwrap();
        assert!(tool.workspace_path.join(&output.path).exists());
    }

    #[tokio::test]
    async fn invalid_diagram_is_a_recoverable_error() {
        let (tool, _dir) = temp_tool();
        let err = tool
            .call(r#"{"diagram": "not a mermaid diagram"}"#)
            .await
            .unwrap_err();

        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(
            recoverable
                .unwrap()
                .message
                .contains("Failed to render Mermaid diagram")
        );
    }

    #[tokio::test]
    async fn requires_a_valid_workspace_id() {
        use crate::core::db::{async_db, initialize_db};
        use tokio_rusqlite::rusqlite;

        let dir = tempfile::tempdir().unwrap();
        let db = async_db(dir.path().to_str().unwrap()).await.unwrap();
        db.call(|conn| {
            initialize_db(conn).expect("Failed to migrate db");
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .unwrap();

        let conf = ToolConfig {
            db,
            api_base_url: String::new(),
            storage_path: String::from("/tmp"),
            index_path: String::from("/tmp/index"),
            vapid_key_path: String::new(),
            session_id: String::from("../escape"),
            notification_url: None,
            skill_registry: None,
            mcp: None,
            api_hostname: String::new(),
            api_key: String::new(),
            model: String::new(),
            decision_model: String::new(),
        };
        assert!(MermaidTool::from_config(&conf).is_err());
    }
}
