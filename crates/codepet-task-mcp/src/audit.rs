use codepet_task_lineage::mcp_audit::{Call, Journal};
use rmcp::{
    model::{CallToolRequestParams, CallToolResponse},
    ErrorData,
};
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

fn shortened(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let mut value: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        value.push('…');
    }
    value
}

fn copy_text(output: &mut Map<String, Value>, input: &Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(text) = input.get(*key).and_then(Value::as_str) {
            output.insert((*key).into(), json!(shortened(text, 280)));
        }
    }
}

fn request_preview(tool: &str, input: &Map<String, Value>) -> Map<String, Value> {
    let mut preview = Map::new();
    let fields: &[&str] = match tool {
        "create-task" | "create-task-run" | "update-task-run" => &[
            "title",
            "goal",
            "solution",
            "description",
            "note",
            "kind",
            "status",
            "delivery",
        ],
        "finish-task-run" => &["conclusion"],
        "comment-task-run" => &["comment", "replyTo"],
        "find-task-runs" => &["query"],
        "read-task-run-details" => &["section", "commit"],
        "get-task-operation" => &["operation"],
        _ => return preview,
    };
    copy_text(&mut preview, input, fields);
    copy_text(&mut preview, input, &["taskId", "runId", "operationId"]);
    for field in ["expectedRevision", "planRevision"] {
        if let Some(value) = input.get(field).and_then(Value::as_u64) {
            preview.insert(field.into(), json!(value));
        }
    }
    if let Some(run) = input.get("initialRun").and_then(Value::as_object) {
        let mut context = Map::new();
        copy_text(
            &mut context,
            run,
            &["title", "goal", "description", "solution", "kind"],
        );
        preview.insert("initialRun".into(), json!(context));
    }
    if let Some(files) = input.get("changedFiles").and_then(Value::as_array) {
        preview.insert("changedFileCount".into(), json!(files.len()));
    }
    if let Some(items) = input
        .get("validationPlan")
        .and_then(|plan| plan["items"].as_array())
    {
        preview.insert("criterionCount".into(), json!(items.len()));
    }
    if let Some(verification) = input.get("verification").and_then(Value::as_object) {
        let mut context = Map::new();
        copy_text(
            &mut context,
            verification,
            &["stage", "target", "environment"],
        );
        if let Some(revision) = verification.get("planRevision").and_then(Value::as_u64) {
            context.insert("planRevision".into(), json!(revision));
        }
        if let Some(results) = verification.get("results").and_then(Value::as_array) {
            context.insert("resultCount".into(), json!(results.len()));
            let items = results
                .iter()
                .take(3)
                .filter_map(Value::as_object)
                .map(|result| {
                    let mut item = Map::new();
                    copy_text(&mut item, result, &["criterionId", "result", "evidence"]);
                    item
                })
                .collect::<Vec<_>>();
            context.insert("results".into(), json!(items));
        }
        preview.insert("verification".into(), json!(context));
    }
    preview
}

pub(super) fn caller(
    info: Option<&rmcp::model::Implementation>,
    user_agent: Option<&str>,
) -> Option<String> {
    if let Some(info) = info.filter(|info| !info.name.trim().is_empty()) {
        let name = shortened(
            info.title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or(&info.name),
            120,
        );
        let version = shortened(info.version.trim(), 40);
        return Some(if version.is_empty() {
            name
        } else {
            format!("{name} {version}")
        });
    }
    user_agent
        .map(str::trim)
        .filter(|header| !header.is_empty())
        .map(|header| shortened(header, 160))
}

fn conversations(input: &Map<String, Value>) -> Vec<String> {
    input
        .get("agentConversation")
        .or_else(|| {
            input
                .get("initialRun")
                .and_then(|run| run.get("agentConversation"))
        })
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(5)
        .map(|id| shortened(id, 220))
        .collect()
}

pub(super) fn begin(
    request: &CallToolRequestParams,
    agent: &str,
    transport: &str,
    caller: Option<String>,
) -> Call {
    let tool = shortened(request.name.as_ref(), 96);
    let arguments = request
        .arguments
        .as_ref()
        .map(|input| request_preview(&tool, input))
        .unwrap_or_default();
    let summary = [
        "conclusion",
        "comment",
        "note",
        "title",
        "goal",
        "query",
        "description",
        "section",
        "operation",
        "status",
    ]
    .iter()
    .find_map(|key| arguments.get(*key).and_then(Value::as_str))
    .or_else(|| {
        arguments
            .get("verification")
            .and_then(|item| item["stage"].as_str())
    })
    .map(|text| shortened(text, 160))
    .unwrap_or_default();
    Call {
        id: uuid::Uuid::new_v4().to_string(),
        started_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64,
        duration_us: None,
        agent: agent.into(),
        caller,
        conversations: request
            .arguments
            .as_ref()
            .map(conversations)
            .unwrap_or_default(),
        transport: transport.into(),
        tool,
        status: "awaiting".into(),
        summary,
        arguments: json!(arguments),
        receipt: Value::Null,
        error: None,
        reply_bytes: None,
    }
}

pub(super) fn complete(
    call: &mut Call,
    duration_us: u64,
    outcome: &Result<CallToolResponse, ErrorData>,
) {
    call.duration_us = Some(duration_us);
    call.status = "success".into();
    match outcome {
        Ok(CallToolResponse::Complete(result)) => {
            let mut text = result
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|value| value.text.as_str()));
            call.reply_bytes = Some(text.clone().map(str::len).sum());
            if result.is_error == Some(true) {
                call.status = "error".into();
                call.error = text.next().map(|error| shortened(error, 420));
            } else if !matches!(
                call.tool.as_str(),
                "find-task-runs" | "read-task-run-details"
            ) {
                if let Some(value) = text
                    .next()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                {
                    let data = value.get("receipt").unwrap_or(&value);
                    let mut receipt = Map::new();
                    if let Some(object) = data.as_object() {
                        copy_text(
                            &mut receipt,
                            object,
                            &["taskId", "runId", "activityId", "status"],
                        );
                    }
                    if let Some(revision) = data["revision"].as_u64() {
                        receipt.insert("revision".into(), json!(revision));
                    }
                    if let Some(status) = value["status"].as_str() {
                        receipt.insert("status".into(), json!(shortened(status, 96)));
                    }
                    call.receipt = json!(receipt);
                }
            }
        }
        Err(error) => {
            call.status = "error".into();
            call.error = Some(shortened(error.message.as_ref(), 420));
        }
        Ok(_) => call.status = "deferred".into(),
    }
}

pub(super) async fn save(journal: Journal, call: Call) {
    let result = tokio::task::spawn_blocking(move || journal.save(&call)).await;
    if let Err(error) = result.unwrap_or_else(|error| Err(error.to_string())) {
        eprintln!("Task MCP activity journal: {error}");
    }
}
