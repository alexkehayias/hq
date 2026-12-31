use anyhow::{Error, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Tool, ToolConfig};
use crate::channels::db::{ensure_channels, find_channel};
use crate::channels::models::ChannelSource;
use crate::channels::validate_channel_id;
use crate::loops::db::{delete_loop, find_all_loops, insert_loop};
use crate::loops::models::Loop;
use crate::loops::supervisor::{self, LoopSupervisorConfig};
use crate::loops::tools::resolve_loop_tools;
use crate::openai::{
    ArrayProperty, Function, Parameters, Property, RecoverableToolError, ToolCall, ToolType,
    parse_tool_args,
};

/// Build a [`LoopSupervisorConfig`] from the shared tool context.
fn loop_supervisor_config(conf: &ToolConfig) -> LoopSupervisorConfig {
    LoopSupervisorConfig {
        db: conf.db.clone(),
        api_base_url: conf.api_base_url.clone(),
        api_hostname: conf.api_hostname.clone(),
        api_key: conf.api_key.clone(),
        model: conf.model.clone(),
        decision_model: conf.decision_model.clone(),
        storage_path: conf.storage_path.clone(),
        index_path: conf.index_path.clone(),
        vapid_key_path: conf.vapid_key_path.clone(),
        mcp: conf.mcp.clone(),
    }
}

#[derive(Serialize)]
pub struct CreateLoopProps {
    pub title: Property,
    pub subscribe_channels: ArrayProperty,
    pub emit_channels: ArrayProperty,
    pub system_prompt: Property,
    pub tools: ArrayProperty,
}

#[derive(Deserialize)]
struct CreateLoopArgs {
    title: String,
    subscribe_channels: Vec<String>,
    system_prompt: String,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    emit_channels: Option<Vec<String>>,
}

#[derive(Serialize)]
pub struct CreateLoopTool {
    pub r#type: ToolType,
    pub function: Function<CreateLoopProps>,
    #[serde(skip)]
    config: LoopSupervisorConfig,
}

#[async_trait]
impl ToolCall for CreateLoopTool {
    async fn call(&self, args: &str) -> Result<String, Error> {
        let fn_args: CreateLoopArgs = parse_tool_args(args)?;

        let title = fn_args.title.trim();
        if title.is_empty() {
            return Err(Error::from(RecoverableToolError::new(
                "A title is required — give the loop a short, descriptive name.",
            )));
        }
        if fn_args.subscribe_channels.is_empty() {
            return Err(Error::from(RecoverableToolError::new(
                "At least one channel is required.",
            )));
        }
        for channel in &fn_args.subscribe_channels {
            if let Err(e) = validate_channel_id(channel) {
                return Err(Error::from(RecoverableToolError::new(&format!(
                    "Invalid channel '{channel}': {e}"
                ))));
            }
        }
        if fn_args.system_prompt.trim().is_empty() {
            return Err(Error::from(RecoverableToolError::new(
                "A system prompt is required — describe what the loop should do with each event.",
            )));
        }

        let emit_channels = fn_args.emit_channels.unwrap_or_default();
        for channel in &emit_channels {
            if let Err(e) = validate_channel_id(channel) {
                return Err(Error::from(RecoverableToolError::new(&format!(
                    "Invalid emit channel '{channel}': {e}"
                ))));
            }
            // loop_emit_channel has a foreign key to channel, so the target must
            // already exist. Report it recoverably rather than as a raw DB error.
            if find_channel(&self.config.db, channel).await?.is_none() {
                return Err(Error::from(RecoverableToolError::new(&format!(
                    "Cannot grant emit permission for channel '{channel}' — no such channel. \
                     Create it with create_channel first."
                ))));
            }
        }

        let id = Uuid::new_v4().to_string();
        let subscribe_display = fn_args.subscribe_channels.join(", ");

        ensure_channels(
            &self.config.db,
            &ChannelSource::Socket,
            &fn_args.subscribe_channels,
        )
        .await?;

        let mut tools = resolve_loop_tools(fn_args.tools.as_deref().unwrap_or(&[]));
        // Emit permission is useless without the tool to exercise it.
        if !emit_channels.is_empty() && !tools.iter().any(|t| t == "emit_channel") {
            tools.push("emit_channel".to_string());
        }

        let record = Loop {
            id: id.clone(),
            title: title.to_string(),
            subscribe_channels: fn_args.subscribe_channels,
            emit_channels: emit_channels.clone(),
            system_prompt: fn_args.system_prompt,
            tools,
            created_at: String::new(),
        };

        insert_loop(&self.config.db, &record).await?;

        // Persisted before starting so a failed start can be rolled back cleanly.
        if let Err(e) = supervisor::start(record, self.config.clone()).await {
            let _ = delete_loop(&self.config.db, &id).await;
            return Err(e);
        }

        let emit_note = if emit_channels.is_empty() {
            String::new()
        } else {
            format!(" It may emit to channel(s): {}.", emit_channels.join(", "))
        };
        Ok(format!(
            "Created loop '{title}' (id: {id}) listening on channel(s): {subscribe_display}.{emit_note} It is now running."
        ))
    }

    fn function_name(&self) -> String {
        Self::NAME.to_string()
    }
}

impl Tool for CreateLoopTool {
    const NAME: &'static str = "create_loop";

    fn from_config(conf: &ToolConfig) -> Result<Self> {
        Ok(Self::new(loop_supervisor_config(conf)))
    }
}

impl CreateLoopTool {
    pub fn new(config: LoopSupervisorConfig) -> Self {
        let function = Function {
            name: Self::NAME.to_string(),
            description: String::from(
                "Create a persistent loop that subscribes to one or more channels and runs an LLM turn for every event published to them. The loop keeps running across server restarts. Use list_loops to inspect loops and delete_loop to remove one.",
            ),
            parameters: Parameters {
                r#type: String::from("object"),
                properties: CreateLoopProps {
                    title: Property::new(
                        "string",
                        "Short, human-readable name for the loop, used to identify it in list_loops and the web UI. Describe the loop's purpose, e.g. \"Morning inbox triage\".",
                    ),
                    subscribe_channels: ArrayProperty::strings(
                        "Channel IDs the loop should subscribe to. Each must be alphanumeric with dashes/underscores. The channel publisher must already be running.",
                    ),
                    emit_channels: ArrayProperty::strings(
                        "Optional channel IDs the loop is permitted to emit to with emit_channel, in addition to any channel it creates itself. Each must already exist; the loop is automatically given the emit_channel tool.",
                    ),
                    system_prompt: Property::new(
                        "string",
                        "Instructions for the loop, appended to the autonomous-agent system prompt. Describe what the loop should do with each event; events arrive as \"[channel] <text>\" user messages.",
                    ),
                    tools: ArrayProperty::strings(
                        "Optional tool names the loop's chat may call (defaults to [\"bash\", \"notify\"]). The bash tool is always included so the loop can read and write its state/ files.",
                    ),
                },
                required: vec![
                    String::from("title"),
                    String::from("subscribe_channels"),
                    String::from("system_prompt"),
                ],
                additional_properties: false,
            },
            strict: false,
        };
        Self {
            r#type: ToolType::Function,
            function,
            config,
        }
    }
}

#[derive(Serialize)]
pub struct ListLoopsProps {}

#[derive(Serialize)]
pub struct ListLoopsTool {
    pub r#type: ToolType,
    pub function: Function<ListLoopsProps>,
    #[serde(skip)]
    config: LoopSupervisorConfig,
}

#[async_trait]
impl ToolCall for ListLoopsTool {
    async fn call(&self, _args: &str) -> Result<String, Error> {
        let loops = find_all_loops(&self.config.db).await?;

        if loops.is_empty() {
            return Ok("No loops are configured.".to_string());
        }

        let running = supervisor::running_ids();
        let mut out = String::new();
        for record in &loops {
            let status = if running.iter().any(|id| id == &record.id) {
                "running"
            } else {
                "stopped"
            };
            let prompt = &record.system_prompt;
            let emit_channels = if record.emit_channels.is_empty() {
                "(none)".to_string()
            } else {
                record.emit_channels.join(", ")
            };
            out.push_str(&format!(
                "- {} [{}] ({status})\n  subscribe channels: {}\n  emit channels: {}\n  tools: {}\n  prompt: {}\n",
                record.title,
                record.id,
                record.subscribe_channels.join(", "),
                emit_channels,
                record.tools.join(", "),
                prompt,
            ));
        }
        Ok(out)
    }

    fn function_name(&self) -> String {
        Self::NAME.to_string()
    }
}

impl Tool for ListLoopsTool {
    const NAME: &'static str = "list_loops";

    fn from_config(conf: &ToolConfig) -> Result<Self> {
        Ok(Self::new(loop_supervisor_config(conf)))
    }
}

impl ListLoopsTool {
    pub fn new(config: LoopSupervisorConfig) -> Self {
        let function = Function {
            name: Self::NAME.to_string(),
            description: String::from(
                "List all persistent channel loops, including whether each is currently running.",
            ),
            parameters: Parameters {
                r#type: String::from("object"),
                properties: ListLoopsProps {},
                required: vec![],
                additional_properties: false,
            },
            strict: false,
        };
        Self {
            r#type: ToolType::Function,
            function,
            config,
        }
    }
}

#[derive(Serialize)]
pub struct DeleteLoopProps {
    pub id: Property,
}

#[derive(Deserialize)]
struct DeleteLoopArgs {
    id: String,
}

#[derive(Serialize)]
pub struct DeleteLoopTool {
    pub r#type: ToolType,
    pub function: Function<DeleteLoopProps>,
    #[serde(skip)]
    config: LoopSupervisorConfig,
}

#[async_trait]
impl ToolCall for DeleteLoopTool {
    async fn call(&self, args: &str) -> Result<String, Error> {
        let fn_args: DeleteLoopArgs = parse_tool_args(args)?;

        // Stop before deleting so an in-flight run cannot write messages after
        // its transcript session rows are removed.
        let stopped = supervisor::stop(&fn_args.id);
        let deleted = delete_loop(&self.config.db, &fn_args.id).await?;

        if deleted == 0 && !stopped {
            return Err(Error::from(RecoverableToolError::new(&format!(
                "No loop with id '{}' was found.",
                fn_args.id
            ))));
        }

        Ok(format!("Deleted loop '{}'.", fn_args.id))
    }

    fn function_name(&self) -> String {
        Self::NAME.to_string()
    }
}

impl Tool for DeleteLoopTool {
    const NAME: &'static str = "delete_loop";

    fn from_config(conf: &ToolConfig) -> Result<Self> {
        Ok(Self::new(loop_supervisor_config(conf)))
    }
}

impl DeleteLoopTool {
    pub fn new(config: LoopSupervisorConfig) -> Self {
        let function = Function {
            name: Self::NAME.to_string(),
            description: String::from(
                "Delete a persistent channel loop by id and stop it if it is running.",
            ),
            parameters: Parameters {
                r#type: String::from("object"),
                properties: DeleteLoopProps {
                    id: Property::new("string", "The id of the loop to delete."),
                },
                required: vec![String::from("id")],
                additional_properties: false,
            },
            strict: false,
        };
        Self {
            r#type: ToolType::Function,
            function,
            config,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::{async_db, initialize_db};
    use tokio_rusqlite::rusqlite;

    async fn setup() -> (tempfile::TempDir, LoopSupervisorConfig) {
        let dir = tempfile::tempdir().unwrap();
        let db = async_db(dir.path().to_str().unwrap()).await.unwrap();
        db.call(|conn| {
            initialize_db(conn).expect("Failed to migrate db");
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .unwrap();

        let storage_path = dir.path().to_str().unwrap().to_string();
        let index_path = dir.path().join("index").to_str().unwrap().to_string();
        let config = LoopSupervisorConfig {
            db,
            api_base_url: "http://localhost".to_string(),
            api_hostname: "localhost".to_string(),
            api_key: "test-key".to_string(),
            model: "test-model".to_string(),
            decision_model: "test-model".to_string(),
            storage_path,
            index_path,
            vapid_key_path: dir.path().join("vapid").to_str().unwrap().to_string(),
            mcp: None,
        };
        (dir, config)
    }

    #[tokio::test]
    async fn create_loop_schema_describes_array_items() {
        let (_dir, config) = setup().await;
        let tool = CreateLoopTool::new(config);
        let json = serde_json::to_value(&tool.function).unwrap();

        let properties = &json["parameters"]["properties"];
        assert_eq!(properties["title"]["type"], "string");
        assert_eq!(properties["subscribe_channels"]["type"], "array");
        assert_eq!(properties["subscribe_channels"]["items"]["type"], "string");
        assert_eq!(properties["emit_channels"]["type"], "array");
        assert_eq!(properties["emit_channels"]["items"]["type"], "string");
        assert_eq!(properties["tools"]["type"], "array");
        assert_eq!(properties["tools"]["items"]["type"], "string");

        let required = json["parameters"]["required"].as_array().unwrap();
        assert_eq!(
            required,
            &vec![
                serde_json::json!("title"),
                serde_json::json!("subscribe_channels"),
                serde_json::json!("system_prompt")
            ]
        );
    }

    #[tokio::test]
    async fn create_loop_invalid_channel_is_recoverable() {
        let (_dir, config) = setup().await;
        let tool = CreateLoopTool::new(config);
        let err = tool
            .call(
                r#"{"title": "Test loop", "subscribe_channels": ["../bad"],
                    "system_prompt": "Do the thing."}"#,
            )
            .await
            .unwrap_err();
        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(recoverable.unwrap().message.contains("Invalid channel"));
    }

    #[tokio::test]
    async fn create_loop_requires_system_prompt() {
        let (_dir, config) = setup().await;
        let tool = CreateLoopTool::new(config);

        // Omitted entirely: serde rejects the args before the handler runs.
        let err = tool
            .call(r#"{"title": "Test loop", "subscribe_channels": ["alpha"]}"#)
            .await
            .unwrap_err();
        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(recoverable.unwrap().message.contains("system_prompt"));

        // Present but blank: rejected by the handler's validation.
        let err = tool
            .call(
                r#"{"title": "Test loop", "subscribe_channels": ["alpha"],
                    "system_prompt": "  "}"#,
            )
            .await
            .unwrap_err();
        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(recoverable.unwrap().message.contains("system prompt"));
    }

    #[tokio::test]
    async fn create_loop_requires_title() {
        let (_dir, config) = setup().await;
        let tool = CreateLoopTool::new(config);

        // Omitted entirely: serde rejects the args before the handler runs.
        let err = tool
            .call(r#"{"subscribe_channels": ["alpha"], "system_prompt": "Do the thing."}"#)
            .await
            .unwrap_err();
        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(recoverable.unwrap().message.contains("title"));

        // Present but blank: rejected by the handler's validation.
        let err = tool
            .call(
                r#"{"title": "  ", "subscribe_channels": ["alpha"],
                    "system_prompt": "Do the thing."}"#,
            )
            .await
            .unwrap_err();
        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(recoverable.unwrap().message.contains("title"));
    }

    #[tokio::test]
    async fn create_loop_unknown_emit_channel_is_recoverable() {
        let (_dir, config) = setup().await;
        let tool = CreateLoopTool::new(config);
        let err = tool
            .call(
                r#"{"title": "Test loop", "subscribe_channels": ["alpha"],
                    "system_prompt": "Do the thing.", "emit_channels": ["ghost"]}"#,
            )
            .await
            .unwrap_err();
        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(
            recoverable.unwrap().message.contains("no such channel"),
            "{}",
            recoverable.unwrap().message
        );
    }

    #[tokio::test]
    async fn delete_loop_unknown_id_is_recoverable() {
        let (_dir, config) = setup().await;
        let tool = DeleteLoopTool::new(config);
        let err = tool.call(r#"{"id": "missing"}"#).await.unwrap_err();
        let recoverable = err.downcast_ref::<RecoverableToolError>();
        assert!(recoverable.is_some());
        assert!(recoverable.unwrap().message.contains("No loop with id"));
    }

    #[tokio::test]
    async fn list_loops_empty_table_is_friendly() {
        let (_dir, config) = setup().await;
        let tool = ListLoopsTool::new(config);
        let out = tool.call("{}").await.unwrap();
        assert!(out.contains("No loops"));
    }
}
