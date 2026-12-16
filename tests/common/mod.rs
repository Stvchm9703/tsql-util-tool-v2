//! Shared test doubles for integration tests: a recording, failure-injecting
//! [`DbSession`] fake.

use std::pin::Pin;

use futures::{Stream, stream};
use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::error::ToolError;

/// In-memory [`DbSession`]: records every attempted call as
/// `(sql, bound params)`, models transactions as pending vs committed writes,
/// rejects writes below the required compatibility level, and can inject a
/// failure at the Nth call (0-based index into `calls`).
pub struct FakeSession {
    /// Every attempted call, in order: (sql, bound parameters).
    pub calls: Vec<(String, Vec<DbValue>)>,
    /// When set, the call with this 0-based index fails with a database error.
    pub fail_at: Option<usize>,
    /// Compatibility level the fake server reports.
    pub compat_level: u16,
    /// Required compatibility level for writes (140 for SQL Server 2017).
    pub required_level: u16,
    /// Whether a transaction is active.
    pub in_transaction: bool,
    /// INSERTs executed inside the active transaction.
    pub pending_writes: u64,
    /// INSERTs that survived commit.
    pub committed_writes: u64,
}

impl FakeSession {
    pub fn new() -> Self {
        Self {
            calls: Vec::new(),
            fail_at: None,
            compat_level: 140,
            required_level: 140,
            in_transaction: false,
            pending_writes: 0,
            committed_writes: 0,
        }
    }

    fn record(&mut self, sql: &str, params: &[DbValue]) -> Result<(), ToolError> {
        self.calls.push((sql.to_string(), params.to_vec()));
        if let Some(n) = self.fail_at
            && n + 1 == self.calls.len()
        {
            return Err(ToolError::Db(format!("injected failure at call {n}")));
        }
        Ok(())
    }

    fn reject_if_compatibility_too_low(&self) -> Result<(), ToolError> {
        if self.compat_level < self.required_level {
            return Err(ToolError::EngineMismatch(format!(
                "server compatibility level {} is below the required {}",
                self.compat_level, self.required_level
            )));
        }
        Ok(())
    }

    fn visible_writes(&self) -> u64 {
        self.committed_writes + u64::from(self.in_transaction) * self.pending_writes
    }

    fn count_row(&self) -> DbRow {
        DbRow {
            columns: vec!["cnt".to_string()],
            values: vec![DbValue::I64(self.visible_writes() as i64)],
        }
    }
}

impl Default for FakeSession {
    fn default() -> Self {
        Self::new()
    }
}

impl DbSession for FakeSession {
    async fn begin(&mut self) -> Result<(), ToolError> {
        self.record("BEGIN TRANSACTION", &[])?;
        if self.in_transaction {
            return Err(ToolError::Db("transaction already active".into()));
        }
        self.in_transaction = true;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64, ToolError> {
        self.record(sql, params)?;
        self.reject_if_compatibility_too_low()?;
        let is_insert = sql.to_ascii_uppercase().contains("INSERT");
        if !self.in_transaction {
            self.committed_writes += u64::from(is_insert);
        } else if is_insert {
            self.pending_writes += 1;
        }
        Ok(u64::from(is_insert))
    }

    async fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
        self.record(sql, params)?;
        if sql.to_ascii_uppercase().contains("COUNT") {
            Ok(vec![self.count_row()])
        } else {
            Ok(Vec::new())
        }
    }

    async fn commit(&mut self) -> Result<(), ToolError> {
        self.record("COMMIT TRANSACTION", &[])?;
        if !self.in_transaction {
            return Err(ToolError::Db("no active transaction".into()));
        }
        self.committed_writes += self.pending_writes;
        self.pending_writes = 0;
        self.in_transaction = false;
        Ok(())
    }

    async fn rollback(&mut self) -> Result<(), ToolError> {
        self.record("ROLLBACK TRANSACTION", &[])?;
        if !self.in_transaction {
            return Err(ToolError::Db("no active transaction".into()));
        }
        self.pending_writes = 0;
        self.in_transaction = false;
        Ok(())
    }

    fn stream_rows<'a>(
        &'a mut self,
        sql: &'a str,
    ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
        // Same row model as query(), resolved synchronously.
        let outcome: Result<Vec<DbRow>, ToolError> = self.record(sql, &[]).map(|()| {
            if sql.to_ascii_uppercase().contains("COUNT") {
                vec![self.count_row()]
            } else {
                Vec::new()
            }
        });
        let items: Vec<Result<DbRow, ToolError>> = match outcome {
            Ok(rows) => rows.into_iter().map(Ok).collect(),
            Err(e) => vec![Err(e)],
        };
        Box::pin(stream::iter(items))
    }
}
