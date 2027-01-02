use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;

use hq::ai::chat::{
    ChatBuilder, InfiniteLoopDetector, InvisibleCharFilter, ToolApproval, ToolApprovalHandler,
    ToolApprovalRequest, ToolSecurityMiddleware,
};
use hq::ai::tools::{
    CalendarTool, DateTimeTool, DecisionTool, SearchTool, SubagentTool, WebSearchTool,
};
use hq::core::db::async_db;
use hq::core::markdown_render;
use hq::openai::{BoxedToolCall, Message, Role};

/// Asks for approval on stdin, so the interactive CLI can run tool calls that
/// middleware flagged instead of hard-rejecting them.
struct StdinApprovalHandler;

#[async_trait]
impl ToolApprovalHandler for StdinApprovalHandler {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval {
        print!(
            "\nApproval required: {}",
            markdown_render::render_for_stdout(&request.reason)
        );
        let mut decisions = HashMap::new();
        for call in &request.tool_calls {
            println!("  {} {}", call.function.name, call.function.arguments);
            print!("Run this tool call? [y/N] ");
            let _ = io::stdout().flush();

            let answer = tokio::task::spawn_blocking(|| {
                let mut line = String::new();
                io::stdin().read_line(&mut line).map(|_| line)
            })
            .await;

            let approved = matches!(
                answer,
                Ok(Ok(line)) if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
            );
            decisions.insert(call.id.clone(), approved);
        }
        ToolApproval::new(decisions)
    }
}

pub async fn run(
    vec_db_path: &str,
    index_path: &str,
    note_search_api_url: Option<&str>,
    api_hostname: &str,
    api_key: &str,
    model: &str,
    decision_model: &str,
) -> Result<()> {
    let db = async_db(vec_db_path)
        .await
        .expect("Failed to connect to db");
    let mut rl = DefaultEditor::new().expect("Editor failed");

    // Create tools
    let search_tool = SearchTool::new(db.clone(), index_path);

    let web_search_tool = if let Some(url) = note_search_api_url {
        WebSearchTool::new(url)
    } else {
        WebSearchTool::default()
    };

    let calendar_tool = if let Some(url) = note_search_api_url {
        CalendarTool::new(db.clone(), url)
    } else {
        // This shouldn't happen - we always have a db now
        CalendarTool::new(db.clone(), "http://localhost:2222")
    };

    let datetime_tool = DateTimeTool::default();
    let decision_tool = DecisionTool::new(api_hostname, api_key, decision_model);
    let subagent_tool = SubagentTool::new(api_hostname, api_key, model);

    let tools: Vec<BoxedToolCall> = vec![
        Box::new(search_tool),
        Box::new(web_search_tool),
        Box::new(calendar_tool),
        Box::new(datetime_tool),
        Box::new(decision_tool),
        Box::new(subagent_tool),
    ];

    let mut chat = ChatBuilder::new(api_hostname, api_key, model)
        .transcript(vec![Message::new(
            Role::System,
            "You are a helpful assistant.",
        )])
        .tools(tools)
        .middleware(vec![
            Box::new(InfiniteLoopDetector::new(3)),
            Box::new(ToolSecurityMiddleware::default()),
            Box::new(InvisibleCharFilter),
        ])
        .approval(Arc::new(StdinApprovalHandler))
        .build();

    loop {
        let readline = rl.readline(">>> ");
        match readline {
            Ok(line) => {
                let user_msg = Message::new(Role::User, line.as_str());
                let resp = chat.next_msg(user_msg).await?;
                if let Some(content) = resp.last().and_then(|msg| msg.text()) {
                    print!("{}", markdown_render::render_for_stdout(content));
                }
            }
            Err(ReadlineError::Interrupted) => break,
            Err(ReadlineError::Eof) => break,
            Err(err) => {
                println!("Error: {:?}", err);
                break;
            }
        }
    }

    Ok(())
}
