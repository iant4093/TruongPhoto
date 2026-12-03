-- 0011 — Focus/detail score of each thumbnail (variance of the Laplacian at 400 px), used to
-- suggest the sharpest shot in a burst. NULL until computed.
ALTER TABLE assets ADD COLUMN sharpness REAL;
