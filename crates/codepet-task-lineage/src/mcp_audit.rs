//! Completed and unanswered task MCP calls share one local, bounded journal across transports.
use crate::Result;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const MAX_CALLS: i64 = 10_000;
const PAGE_SIZE: usize = 30;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Call {
    pub id: String,
    pub started_at: i64,
    pub duration_us: Option<u64>,
    pub agent: String,
    pub caller: Option<String>,
    pub conversations: Vec<String>,
    pub transport: String,
    pub tool: String,
    pub status: String,
    pub summary: String,
    pub arguments: Value,
    pub receipt: Value,
    pub error: Option<String>,
    pub reply_bytes: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Filter {
    pub agent: Option<String>,
    pub caller: Option<String>,
    pub tool: Option<String>,
    pub status: Option<String>,
    pub query: Option<String>,
    pub before: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub items: Vec<Call>,
    pub next_before: Option<i64>,
    pub agents: Vec<String>,
    pub callers: Vec<String>,
    pub tools: Vec<String>,
}

#[derive(Clone)]
pub struct Journal {
    path: PathBuf,
    writer: Arc<Mutex<Option<Connection>>>,
}

impl Journal {
    pub fn new(data: &Path) -> Self {
        Self {
            path: data.join("tasks/mcp-audit.sqlite3"),
            writer: Arc::new(Mutex::new(None)),
        }
    }

    fn open_writer(&self) -> Result<Connection> {
        std::fs::create_dir_all(self.path.parent().unwrap()).map_err(|error| error.to_string())?;
        let db = Connection::open(&self.path).map_err(|error| error.to_string())?;
        db.busy_timeout(Duration::from_millis(25))
            .map_err(|error| error.to_string())?;
        let mode: String = db
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if mode != "wal" {
            db.pragma_update(None, "journal_mode", "WAL")
                .map_err(|error| error.to_string())?;
        }
        db.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|error| error.to_string())?;
        if !ready(&db)? {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS mcp_calls (
                 seq INTEGER PRIMARY KEY,
                 id TEXT NOT NULL UNIQUE,
                 agent TEXT NOT NULL,
                 caller TEXT,
                 tool TEXT NOT NULL,
                 status TEXT NOT NULL,
                 body TEXT NOT NULL
             );",
            )
            .map_err(|error| error.to_string())?;
        }
        Ok(db)
    }

    pub fn save(&self, call: &Call) -> Result<()> {
        let body = serde_json::to_string(call).map_err(|error| error.to_string())?;
        let mut writer = self.writer.lock().map_err(|error| error.to_string())?;
        if writer.is_none() {
            *writer = Some(self.open_writer()?);
        }
        let transaction = writer
            .as_mut()
            .unwrap()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "INSERT INTO mcp_calls(id,agent,caller,tool,status,body) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(id) DO UPDATE SET status=excluded.status,body=excluded.body",
                params![
                    call.id,
                    call.agent,
                    call.caller,
                    call.tool,
                    call.status,
                    body
                ],
            )
            .map_err(|error| error.to_string())?;
        // Trim on admission. A late result on an already pruned call stays bounded as well.
        transaction
            .execute(
                "DELETE FROM mcp_calls WHERE seq <= (SELECT MAX(seq) FROM mcp_calls) - ?1",
                [MAX_CALLS],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }

    pub fn page(&self, filter: Filter) -> Result<Page> {
        let mut page = Page {
            items: vec![],
            next_before: None,
            agents: vec![],
            callers: vec![],
            tools: vec![],
        };
        if !self.path.is_file() {
            return Ok(page);
        }
        let db = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
        db.busy_timeout(Duration::from_millis(25))
            .map_err(|error| error.to_string())?;
        if !ready(&db)? {
            return Ok(page);
        }
        let query = filter
            .query
            .unwrap_or_default()
            .chars()
            .take(180)
            .collect::<String>();
        let mut statement = db
            .prepare(
                "SELECT seq,body FROM mcp_calls
             WHERE (?1 IS NULL OR seq < ?1)
             AND (?2 IS NULL OR agent=?2)
             AND (?3 IS NULL OR caller=?3)
             AND (?4 IS NULL OR tool=?4)
             AND (?5 IS NULL OR status=?5)
             AND (?6 = '' OR instr(lower(body), lower(?6)) > 0)
             ORDER BY seq DESC LIMIT ?7",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = statement
            .query(params![
                filter.before,
                filter.agent,
                filter.caller,
                filter.tool,
                filter.status,
                query.trim(),
                (PAGE_SIZE + 1) as i64
            ])
            .map_err(|error| error.to_string())?;
        let mut last = None;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            if page.items.len() == PAGE_SIZE {
                page.next_before = last;
                break;
            }
            last = Some(row.get(0).map_err(|error| error.to_string())?);
            let body: String = row.get(1).map_err(|error| error.to_string())?;
            page.items
                .push(serde_json::from_str(&body).map_err(|error| error.to_string())?);
        }
        page.agents = choices(
            &db,
            "SELECT DISTINCT agent FROM mcp_calls ORDER BY agent LIMIT 60",
        )?;
        page.callers = choices(&db, "SELECT DISTINCT caller FROM mcp_calls WHERE caller IS NOT NULL ORDER BY caller LIMIT 60")?;
        page.tools = choices(
            &db,
            "SELECT DISTINCT tool FROM mcp_calls ORDER BY tool LIMIT 60",
        )?;
        Ok(page)
    }
}

fn ready(db: &Connection) -> Result<bool> {
    db.query_row(
        "SELECT 1 FROM sqlite_schema WHERE name='mcp_calls' AND type='table'",
        [],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(|error| error.to_string())
}

fn choices(db: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut query = db.prepare(sql).map_err(|error| error.to_string())?;
    let items = query
        .query_map([], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    items
        .collect::<rusqlite::Result<_>>()
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn journal_updates_the_same_call_and_pages_across_connections() {
        let temp = tempfile::tempdir().unwrap();
        let writer = Journal::new(temp.path());
        let reader = Journal::new(temp.path());
        assert!(reader.page(Filter::default()).unwrap().items.is_empty());
        let mut call = Call {
            id: "call-0".into(),
            started_at: 123,
            duration_us: None,
            agent: "codex".into(),
            caller: Some("Client 1".into()),
            conversations: vec![],
            transport: "stdio".into(),
            tool: "find-task-runs".into(),
            status: "awaiting".into(),
            summary: "Recent task".into(),
            arguments: json!({"query":"Recent task"}),
            receipt: Value::Null,
            error: None,
            reply_bytes: None,
        };
        writer.save(&call).unwrap();
        assert_eq!(
            reader.page(Filter::default()).unwrap().items[0].status,
            "awaiting"
        );
        call.status = "success".into();
        call.duration_us = Some(1250);
        writer.save(&call).unwrap();
        let page = reader.page(Filter::default()).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].duration_us, Some(1250));
        for index in 1..35 {
            call.id = format!("call-{index}");
            call.transport = "http".into();
            writer.save(&call).unwrap();
        }
        let filter = Filter {
            caller: Some("Client 1".into()),
            query: Some("recent".into()),
            ..Default::default()
        };
        let page = reader.page(filter).unwrap();
        assert_eq!(page.items.len(), 30);
        assert_eq!(page.callers, ["Client 1"]);
        assert_eq!(page.items[0].id, "call-34");
        let old = reader
            .page(Filter {
                before: page.next_before,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(old.items.len(), 5);
        assert_eq!(old.items.last().unwrap().id, "call-0");
        assert!(old.next_before.is_none());
    }
}
