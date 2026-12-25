CREATE TABLE IF NOT EXISTS usage_index_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_index_files (
    file_id TEXT PRIMARY KEY,
    agent_kind TEXT NOT NULL,
    storage_root TEXT NOT NULL,
    account_label TEXT NOT NULL,
    native_session_id TEXT NOT NULL,
    locator TEXT NOT NULL,
    format TEXT NOT NULL,
    origin TEXT NOT NULL DEFAULT 'unknown',
    project_path TEXT,
    title TEXT,
    native_created_at_us INTEGER,
    generation INTEGER NOT NULL DEFAULT 1,
    published_generation INTEGER NOT NULL DEFAULT 0,
    byte_offset INTEGER NOT NULL DEFAULT 0,
    file_dev INTEGER,
    file_ino INTEGER,
    file_size INTEGER NOT NULL DEFAULT 0,
    file_mtime_ns INTEGER NOT NULL DEFAULT 0,
    anchor_sha256 TEXT,
    parser_version TEXT NOT NULL DEFAULT '',
    checkpoint_json TEXT NOT NULL DEFAULT '{}',
    scan_state TEXT NOT NULL DEFAULT 'queued',
    error_code TEXT,
    scanned_at_us INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS usage_index_events (
    file_id TEXT NOT NULL REFERENCES usage_index_files(file_id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    record_key TEXT NOT NULL,
    usage_at_us INTEGER,
    model TEXT,
    project_path TEXT,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    cost_microusd INTEGER,
    price_version TEXT,
    price_model TEXT,
    price_fallback INTEGER NOT NULL DEFAULT 0,
    quality TEXT NOT NULL DEFAULT 'complete',
    PRIMARY KEY (file_id, generation, record_key)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS usage_index_session_days (
    timezone TEXT NOT NULL,
    session_key TEXT NOT NULL,
    day TEXT NOT NULL,
    model TEXT NOT NULL,
    project_path TEXT NOT NULL,
    agent_kind TEXT NOT NULL,
    storage_root TEXT NOT NULL,
    native_session_id TEXT NOT NULL,
    origin TEXT NOT NULL DEFAULT 'unknown',
    title TEXT,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    cost_microusd INTEGER NOT NULL DEFAULT 0,
    priced_records INTEGER NOT NULL DEFAULT 0,
    fallback_records INTEGER NOT NULL DEFAULT 0,
    request_count INTEGER NOT NULL DEFAULT 0,
    last_usage_at_us INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (timezone, session_key, day, model, project_path)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS usage_index_prompts (
    file_id TEXT NOT NULL REFERENCES usage_index_files(file_id) ON DELETE CASCADE,
    prompt_seq INTEGER NOT NULL,
    byte_offset INTEGER NOT NULL DEFAULT 0,
    byte_len INTEGER NOT NULL DEFAULT 0,
    line_number INTEGER NOT NULL DEFAULT 0,
    created_at_us INTEGER NOT NULL DEFAULT 0,
    project_path TEXT NOT NULL DEFAULT '',
    snippet TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (file_id, prompt_seq)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_uif_agent_session ON usage_index_files(agent_kind, native_session_id);
CREATE INDEX IF NOT EXISTS idx_uie_time ON usage_index_events(usage_at_us, file_id, generation);
CREATE INDEX IF NOT EXISTS idx_uisd_tz_day ON usage_index_session_days(timezone, day, agent_kind, model);
CREATE INDEX IF NOT EXISTS idx_uisd_tz_agent_day ON usage_index_session_days(timezone, agent_kind, day);
CREATE INDEX IF NOT EXISTS idx_uisd_session_key ON usage_index_session_days(session_key);
CREATE INDEX IF NOT EXISTS idx_uisd_project_recent ON usage_index_session_days(project_path, last_usage_at_us DESC);
CREATE INDEX IF NOT EXISTS idx_uisd_day_root ON usage_index_session_days(day, storage_root);
CREATE INDEX IF NOT EXISTS idx_uif_root_label ON usage_index_files(storage_root, account_label);
CREATE INDEX IF NOT EXISTS idx_uip_time ON usage_index_prompts(created_at_us DESC, file_id, prompt_seq);
CREATE INDEX IF NOT EXISTS idx_uip_project_time ON usage_index_prompts(project_path, created_at_us DESC, file_id, prompt_seq);
