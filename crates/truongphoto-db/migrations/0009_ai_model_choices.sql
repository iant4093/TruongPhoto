-- 0009_ai_model_choices.sql — Ask AI "Gemma 4 12B" chat tier + Text in Photos quality choice
--
-- SQLite cannot alter CHECK constraints, so `ai_index_state` is rebuilt to accept the new
-- `tier2_plus` chat tier (Gemma 4 12B, between E4B and 26B-A4B) and gains `ocr_quality`
-- ('standard' = PP-OCRv6 small, 'better' = PP-OCRv6 medium). Nothing references this table.

CREATE TABLE ai_index_state_new (
    id                  INTEGER PRIMARY KEY CHECK (id = 1),
    active_vision_tier  TEXT NOT NULL DEFAULT 'tier2' CHECK (active_vision_tier IN ('tier1', 'tier2', 'tier3')),
    staging_vision_tier TEXT CHECK (staging_vision_tier IS NULL OR staging_vision_tier IN ('tier1', 'tier2', 'tier3')),
    paused              INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    idle_unload_secs    INTEGER NOT NULL DEFAULT 300,
    updated_at_ms       INTEGER NOT NULL,
    active_chat_tier    TEXT NOT NULL DEFAULT 'tier0'
        CHECK (active_chat_tier IN ('tier0', 'tier1', 'tier2', 'tier2_plus', 'tier3')),
    vlm_rerank_enabled  INTEGER NOT NULL DEFAULT 0 CHECK (vlm_rerank_enabled IN (0, 1)),
    ocr_quality         TEXT NOT NULL DEFAULT 'standard' CHECK (ocr_quality IN ('standard', 'better'))
);

INSERT INTO ai_index_state_new (
    id, active_vision_tier, staging_vision_tier, paused, idle_unload_secs, updated_at_ms,
    active_chat_tier, vlm_rerank_enabled
)
SELECT id, active_vision_tier, staging_vision_tier, paused, idle_unload_secs, updated_at_ms,
       active_chat_tier, vlm_rerank_enabled
FROM ai_index_state;

DROP TABLE ai_index_state;
ALTER TABLE ai_index_state_new RENAME TO ai_index_state;

INSERT OR IGNORE INTO ai_index_state (id, active_vision_tier, staging_vision_tier, paused, idle_unload_secs, updated_at_ms)
VALUES (1, 'tier2', NULL, 0, 300, 0);
