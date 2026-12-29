-- Recording a new preview used to sum every cached file while holding
-- the SQLite writer. Keep one total in the same transaction as the rows.
CREATE TABLE cache_usage (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    total_bytes INTEGER NOT NULL CHECK (total_bytes >= 0)
);
INSERT INTO cache_usage (id, total_bytes)
SELECT 1, COALESCE(SUM(size_bytes), 0) FROM lru_cache_entries;

CREATE TRIGGER cache_bytes_added AFTER INSERT ON lru_cache_entries
BEGIN
    UPDATE cache_usage SET total_bytes = total_bytes + NEW.size_bytes WHERE id = 1;
END;

CREATE TRIGGER cache_bytes_changed AFTER UPDATE OF size_bytes ON lru_cache_entries
WHEN NEW.size_bytes <> OLD.size_bytes
BEGIN
    UPDATE cache_usage SET total_bytes = total_bytes - OLD.size_bytes + NEW.size_bytes WHERE id = 1;
END;

-- Includes eviction, explicit removal and cascades from asset deletion.
CREATE TRIGGER cache_bytes_removed AFTER DELETE ON lru_cache_entries
BEGIN
    UPDATE cache_usage SET total_bytes = total_bytes - OLD.size_bytes WHERE id = 1;
END;
