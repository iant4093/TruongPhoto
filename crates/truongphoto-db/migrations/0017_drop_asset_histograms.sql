-- 0017_drop_asset_histograms.sql — Histograms are computed from the thumbnail when the detail
-- panel asks for one, instead of being stored for every photo (about 2 KB each).
DROP TABLE IF EXISTS asset_histograms;
