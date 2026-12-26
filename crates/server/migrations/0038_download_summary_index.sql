-- Cover per-user download summary counts and dismissed-row filtering.
CREATE INDEX download_user_summary_idx ON download (user_id, dismissed_at, status);
