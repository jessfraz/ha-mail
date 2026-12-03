-- Item revisions change for inbox-visible provider changes, independently of
-- observation timestamps. A mailbox counter also captures insertions and removals.
ALTER TABLE sync_state ADD COLUMN inbox_revision INTEGER NOT NULL DEFAULT 0;
CREATE TRIGGER inbox_item_insert AFTER INSERT ON items BEGIN
    UPDATE sync_state SET inbox_revision = inbox_revision + 1 WHERE singleton = 1;
END;
CREATE TRIGGER inbox_item_update AFTER UPDATE OF revision ON items
WHEN OLD.revision <> NEW.revision BEGIN
    UPDATE sync_state SET inbox_revision = inbox_revision + 1 WHERE singleton = 1;
END;
CREATE TRIGGER inbox_item_delete AFTER DELETE ON items BEGIN
    UPDATE sync_state SET inbox_revision = inbox_revision + 1 WHERE singleton = 1;
END;
