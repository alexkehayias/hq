use std::sync::{Arc, RwLock};

use serde::Deserialize;
use tokio_rusqlite::Connection;

use crate::routes::chat::ApprovalRegistry;
use crate::routes::chat::TerminalRegistry;
use crate::routes::chat::stream::ChatStreamRegistry;
use hq::ai::skills::SkillRegistry;
use hq::core::AppConfig;
use hq::mcp::McpManager;

#[derive(Debug, Deserialize, Clone)]
pub struct LastSelection {
    pub id: String,
    pub title: String,
    pub file_name: String,
}

#[derive(Clone)]
pub struct AppState {
    // Stores the latest search hit selected by the user
    pub latest_selection: Option<LastSelection>,
    pub db: Connection,
    pub config: AppConfig,
    pub skill_registry: Arc<RwLock<SkillRegistry>>,
    // In-flight (and recently finished) chat streams, keyed by session id, so
    // a reconnecting client can resume a response mid-generation.
    pub streams: ChatStreamRegistry,
    // Interactive bashkit shells, keyed by session id, so working directory
    // and shell state persist across terminal commands.
    pub terminals: TerminalRegistry,
    // Tool-call approval prompts awaiting the user's answer, keyed by approval
    // id. In-memory only: a restart drops unanswered prompts.
    pub approvals: ApprovalRegistry,
    // Lazily connected MCP servers whose tools are offered to the agent.
    pub mcp: Arc<McpManager>,
}

impl AppState {
    pub fn new(db: Connection, config: AppConfig, skill_registry: SkillRegistry) -> Self {
        let mcp = Arc::new(McpManager::from_config(db.clone(), &config));
        Self {
            latest_selection: None,
            db,
            config,
            skill_registry: Arc::new(RwLock::new(skill_registry)),
            streams: ChatStreamRegistry::default(),
            terminals: TerminalRegistry::default(),
            approvals: ApprovalRegistry::default(),
            mcp,
        }
    }
}
