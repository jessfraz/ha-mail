-- Only locators and retry state are retained here. Each database has one
-- immutable mailbox binding. A completed decision survives companion restarts.
CREATE TABLE utility_reviews (
    item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    retry_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX utility_reviews_due ON utility_reviews(retry_at, item_id)
    WHERE retry_at IS NOT NULL;
