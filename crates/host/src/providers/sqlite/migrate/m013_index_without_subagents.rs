use rusqlite::Connection;

/// A subagent is a branch of its caller's session, so every indexed session
/// is top level and its spend is its own cost.
pub fn up(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DROP INDEX idx_session_index_activity;
         DROP INDEX idx_session_index_spend;
         DROP INDEX idx_session_index_tokens;
         DROP INDEX idx_session_index_top_level_last_event;
         DROP INDEX idx_session_index_turns;
         ALTER TABLE session_index DROP COLUMN top_level;
         ALTER TABLE session_index DROP COLUMN sub_agent_cost;
         UPDATE session_index SET spend = CAST(cost AS REAL);
         CREATE INDEX idx_session_index_activity
             ON session_index (tenant_id, activity, last_event_at DESC, session_id DESC);
         CREATE INDEX idx_session_index_spend
             ON session_index (tenant_id, spend DESC, session_id DESC);
         CREATE INDEX idx_session_index_tokens
             ON session_index (tenant_id, total_tokens DESC, session_id DESC);
         CREATE INDEX idx_session_index_turns
             ON session_index (tenant_id, turns DESC, session_id DESC);",
    )
}
