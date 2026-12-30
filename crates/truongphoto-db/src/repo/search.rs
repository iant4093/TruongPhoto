use crate::error::DbResult;
use crate::rbac_sql;
use crate::repo::assets::{row_to_asset_summary, ASSET_SUMMARY_COLUMNS};
use roaring::RoaringBitmap;
use rusqlite::{params_from_iter, types::Value, Connection};
use std::collections::{HashMap, HashSet};
use truongphoto_core::models::{AiTier, AssetKind, AssetSummary, SearchRequest};
use truongphoto_core::rbac::RbacScope;

const DEFAULT_SEARCH_LIMIT: u32 = 60;
const MAX_SEARCH_LIMIT: u32 = 500;

/// RBAC- and filter-scoped candidate assets and vision vector slots for hybrid search.
#[derive(Debug, Clone, Default)]
pub struct FilteredSearchCandidates {
    /// Candidate assets; left empty when `unrestricted` (every visible asset is a candidate).
    pub asset_ids: HashSet<String>,
    pub vector_ids: RoaringBitmap,
    /// No filter narrows the search and the profile sees every folder: `asset_ids` isn't built
    /// (OCR and metadata queries apply the same visibility rules themselves).
    pub unrestricted: bool,
}

impl FilteredSearchCandidates {
    /// The asset allow-list to pass to `search_ocr_fts`: `None` when every visible asset counts.
    pub fn asset_filter(&self) -> Option<&HashSet<String>> {
        if self.unrestricted {
            None
        } else {
            Some(&self.asset_ids)
        }
    }
}

fn escape_like_lower(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    for ch in raw.trim().to_ascii_lowercase().chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out
}

fn tokenize_search_words(raw: &str) -> Vec<String> {
    raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '-' && c != '.'))
        .map(|s| s.trim_end_matches('.'))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn geo_synonym_variant(tok: &str) -> Option<&'static str> {
    match tok {
        "mount" => Some("mt"),
        "mt" => Some("mount"),
        "saint" => Some("st"),
        "st" => Some("saint"),
        "fort" => Some("ft"),
        "ft" => Some("fort"),
        "grad" => Some("graduation"),
        "graduation" => Some("grad"),
        "bday" => Some("birthday"),
        "birthday" => Some("bday"),
        "xmas" => Some("christmas"),
        "christmas" => Some("xmas"),
        _ => None,
    }
}

fn parse_focal_mm_token(tok: &str) -> Option<f64> {
    let lower = tok.trim().to_ascii_lowercase();
    let num_str = lower.strip_suffix("mm")?;
    let val = num_str.parse::<f64>().ok()?;
    if val.is_finite() && (1.0..=2000.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn parse_aperture_f_token(tok: &str) -> Option<f64> {
    let lower = tok.trim().to_ascii_lowercase();
    let num_str = lower
        .strip_prefix("f/")
        .or_else(|| lower.strip_prefix('f'))?;
    if num_str.is_empty() || !num_str.chars().next()?.is_ascii_digit() {
        return None;
    }
    let val = num_str.parse::<f64>().ok()?;
    if val.is_finite() && (0.7..=64.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn parse_iso_token(tok: &str) -> Option<i64> {
    let lower = tok.trim().to_ascii_lowercase();
    let num_str = lower.strip_prefix("iso")?;
    if num_str.is_empty() {
        return None;
    }
    let val = num_str.parse::<i64>().ok()?;
    if (25..=1_000_000).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn parse_shutter_speed_token(tok: &str) -> Option<f64> {
    let lower = tok.trim().to_ascii_lowercase();
    let has_unit = lower.ends_with("sec") || lower.ends_with('s');
    let stripped = lower
        .strip_suffix("sec")
        .or_else(|| lower.strip_suffix('s'))
        .unwrap_or(&lower);
    if let Some((num, den)) = stripped.split_once('/') {
        let n = num.parse::<f64>().ok()?;
        let d = den.parse::<f64>().ok()?;
        if n > 0.0 && d >= 1.0 && n / d <= 3600.0 {
            return Some(n / d);
        }
    } else if has_unit && !stripped.is_empty() {
        let val = stripped.parse::<f64>().ok()?;
        if val.is_finite() && val > 0.0 && val <= 3600.0 {
            return Some(val);
        }
    }
    None
}

fn tokenize_geo_words(raw: &str) -> Vec<String> {
    const GEO_WRAPPERS: &[&str] = &[
        "trip", "trips", "vacation", "visit", "pics", "photos", "pictures", "event", "folder",
        "album",
    ];
    let mut tokens = tokenize_search_words(raw);
    while tokens.len() > 1
        && tokens
            .last()
            .is_some_and(|last| GEO_WRAPPERS.contains(&last.as_str()))
    {
        tokens.pop();
    }
    tokens
}

// Our bundled SQLite LIKE already folds ASCII. Skip the expression on
// absent fields. An explicit false for NULL is important for NOT (place).
fn contains_text(column: &str, param: usize) -> String {
    format!("({column} IS NOT NULL AND {column} LIKE ?{param} ESCAPE '\\')")
}

fn place_fields(terms: &mut Vec<String>, idx: usize, country: bool) {
    for col in [
        "v.effective_geo_city",
        "v.effective_geo_admin1",
        "v.effective_title",
        "v.effective_description",
    ] {
        terms.push(contains_text(col, idx));
    }
    if country {
        terms.push(contains_text("v.effective_geo_country", idx));
        terms.push(contains_text("v.effective_geo_country_code", idx));
    }
    // Resolve matching folders once. Keep file matches indexed per asset
    // to avoid collecting a library-sized list for a common path fragment.
    terms.push(format!(
        "v.folder_id IN (SELECT id FROM folders WHERE name LIKE ?{idx} ESCAPE '\\')"
    ));
    terms.push(format!("EXISTS (SELECT 1 FROM asset_files af_g WHERE af_g.asset_id = v.id AND af_g.rel_path LIKE ?{idx} ESCAPE '\\')"));
}

fn build_geo_match_expr(geo_query: &str, params: &mut Vec<Value>) -> Option<String> {
    let tokens = tokenize_geo_words(geo_query);
    if tokens.is_empty() {
        return None;
    }
    let mut geo_token_checks = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let mut terms = Vec::new();
        params.push(Value::Text(format!("%{}%", escape_like_lower(&tok))));
        place_fields(&mut terms, params.len(), true);
        if let Some(alt) = geo_synonym_variant(&tok) {
            params.push(Value::Text(format!("%{}%", escape_like_lower(alt))));
            place_fields(&mut terms, params.len(), false);
        }
        geo_token_checks.push(format!("({})", terms.join(" OR ")));
    }
    Some(format!("({})", geo_token_checks.join(" AND ")))
}

fn append_deterministic_filters(
    scope: &RbacScope,
    req: &SearchRequest,
    params: &mut Vec<Value>,
    where_clauses: &mut Vec<String>,
) -> bool {
    if let Some(folder_id) = req.folder_id.as_deref() {
        if !scope.allows_folder(folder_id) {
            return false;
        }
        let idx = params.len() + 1;
        params.push(Value::Text(folder_id.to_string()));
        where_clauses.push(format!("v.folder_id = ?{idx}"));
    }

    where_clauses.push("v.deleted_at_ms IS NULL".to_string());
    where_clauses.push("v.is_hidden = 0".to_string());
    where_clauses.push(rbac_sql::folder_clause("v", scope, params));

    let is_admin = matches!(scope, RbacScope::AdminAll);
    if let Some(person_ids) = req.person_ids.as_ref() {
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for pid in person_ids {
            let trimmed = pid.trim();
            if trimmed.is_empty() || !seen.insert(trimmed) {
                continue;
            }
            params.push(Value::Text(trimmed.to_string()));
            ids.push(format!("?{}", params.len()));
        }
        // The same visibility rules apply to both forms. Alternatives can
        // share a single indexed lookup. An intersection needs one per ID.
        let mut restrict = |predicate: &str| {
            let sql = if is_admin {
                format!("v.id IN (SELECT f.asset_id FROM faces f WHERE f.ignored=0 AND f.person_id {predicate})")
            } else {
                format!("v.id IN (SELECT f.asset_id FROM faces f JOIN people p ON p.id = f.person_id WHERE f.ignored=0 AND f.person_id {predicate} AND p.is_hidden = 0)")
            };
            where_clauses.push(sql);
        };
        if req.match_any_person && ids.len() > 1 {
            restrict(&format!("IN ({})", ids.join(", ")));
        } else {
            for id in ids {
                restrict(&format!("= {id}"));
            }
        }
    }

    if let Some(exclude_person_ids) = req.exclude_person_ids.as_ref() {
        let mut seen = HashSet::new();
        for pid in exclude_person_ids {
            let trimmed = pid.trim();
            if trimmed.is_empty() || !seen.insert(trimmed) {
                continue;
            }
            let idx = params.len() + 1;
            params.push(Value::Text(trimmed.to_string()));
            if is_admin {
                where_clauses.push(format!(
                    "NOT EXISTS (SELECT 1 FROM faces f_ep WHERE f_ep.asset_id = v.id AND f_ep.ignored=0 AND f_ep.person_id = ?{idx})"
                ));
            } else {
                where_clauses.push(format!(
                    "NOT EXISTS (SELECT 1 FROM faces f_ep JOIN people p_ep ON p_ep.id = f_ep.person_id WHERE f_ep.asset_id = v.id AND f_ep.ignored=0 AND f_ep.person_id = ?{idx} AND p_ep.is_hidden = 0)"
                ));
            }
        }
    }

    if let Some(has_people) = req.has_people {
        if has_people {
            if is_admin {
                where_clauses.push(
                    "EXISTS (SELECT 1 FROM faces f_hp WHERE f_hp.ignored=0 AND f_hp.asset_id = v.id)".to_string(),
                );
            } else {
                where_clauses.push(
                    "EXISTS (SELECT 1 FROM faces f_hp LEFT JOIN people p_hp ON p_hp.id = f_hp.person_id WHERE f_hp.ignored=0 AND f_hp.asset_id = v.id AND (f_hp.person_id IS NULL OR p_hp.is_hidden = 0))"
                        .to_string(),
                );
            }
        } else if is_admin {
            where_clauses.push(
                "NOT EXISTS (SELECT 1 FROM faces f_np WHERE f_np.ignored=0 AND f_np.asset_id = v.id)".to_string(),
            );
        } else {
            where_clauses.push(
                "NOT EXISTS (SELECT 1 FROM faces f_np LEFT JOIN people p_np ON p_np.id = f_np.person_id WHERE f_np.ignored=0 AND f_np.asset_id = v.id AND (f_np.person_id IS NULL OR p_np.is_hidden = 0))"
                    .to_string(),
            );
        }
    }

    if req.min_faces.is_some() || req.max_faces.is_some() {
        let face_count_subquery = if is_admin {
            "(SELECT COUNT(*) FROM faces f_cnt WHERE f_cnt.ignored=0 AND f_cnt.asset_id = v.id)"
        } else {
            "(SELECT COUNT(*) FROM faces f_cnt LEFT JOIN people p_cnt ON p_cnt.id = f_cnt.person_id WHERE f_cnt.ignored=0 AND f_cnt.asset_id = v.id AND (f_cnt.person_id IS NULL OR p_cnt.is_hidden = 0))"
        };
        if let Some(min_f) = req.min_faces {
            let idx = params.len() + 1;
            params.push(Value::Integer(i64::from(min_f)));
            where_clauses.push(format!("{face_count_subquery} >= ?{idx}"));
        }
        if let Some(max_f) = req.max_faces {
            let idx = params.len() + 1;
            params.push(Value::Integer(i64::from(max_f)));
            where_clauses.push(format!("{face_count_subquery} <= ?{idx}"));
        }
    }

    if let Some(tags) = req.tags.as_ref() {
        let mut seen = HashSet::new();
        for tag in tags {
            let trimmed = tag.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if !seen.insert(lower) {
                continue;
            }
            let idx = params.len() + 1;
            params.push(Value::Text(trimmed.to_string()));
            where_clauses.push(format!(
                "EXISTS (SELECT 1 FROM media_tags mt WHERE mt.asset_id = v.id AND mt.state = 'active' AND mt.tag = ?{idx})"
            ));
        }
    }

    if let Some(camera_model) = req.camera_model.as_deref() {
        let tokens = tokenize_search_words(camera_model);
        if !tokens.is_empty() {
            let mut token_checks = Vec::with_capacity(tokens.len());
            for tok in tokens {
                let idx = params.len() + 1;
                params.push(Value::Text(format!("%{}%", escape_like_lower(&tok))));
                token_checks.push(format!(
                    "LOWER(COALESCE(dpm_c.camera_make, '') || ' ' || COALESCE(dpm_c.camera_model, '') || ' ' || COALESCE(v.camera_model, '')) LIKE ?{idx} ESCAPE '\\'"
                ));
            }
            where_clauses.push(format!(
                "EXISTS (SELECT 1 FROM deterministic_photo_meta dpm_c WHERE dpm_c.asset_id = v.id AND {})",
                token_checks.join(" AND ")
            ));
        }
    }

    let has_photo_exif_filters = req
        .lens_model
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || req.focal_length_min_mm.is_some()
        || req.focal_length_max_mm.is_some()
        || req.aperture_min_f.is_some()
        || req.aperture_max_f.is_some()
        || req.iso_min.is_some()
        || req.iso_max.is_some()
        || req.shutter_speed_min_sec.is_some()
        || req.shutter_speed_max_sec.is_some();

    if has_photo_exif_filters {
        let mut exif_checks = Vec::new();

        if let Some(lens) = req.lens_model.as_deref() {
            for tok in tokenize_search_words(lens) {
                let norm_tok = tok.replace("f/", "f");
                let idx = params.len() + 1;
                params.push(Value::Text(format!("%{}%", escape_like_lower(&norm_tok))));
                exif_checks.push(format!(
                    "REPLACE(LOWER(COALESCE(dpm_e.lens_model, '')), 'f/', 'f') LIKE ?{idx} ESCAPE '\\'"
                ));
            }
        }

        let (fl_min, fl_max) = match (req.focal_length_min_mm, req.focal_length_max_mm) {
            (Some(lo), Some(hi)) if (hi - lo).abs() < 0.2 => (Some(lo - 0.6), Some(hi + 0.6)),
            pair => pair,
        };
        // Evaluate focal-length range symmetrically on either actual focal length OR 35mm-equivalent
        // focal length so APS-C / M43 shots (e.g. 56mm actual / 90mm 35mm-eq) match exact queries.
        match (fl_min, fl_max) {
            (Some(lo), Some(hi)) => {
                let lo_idx = params.len() + 1;
                params.push(Value::Real(lo));
                let hi_idx = params.len() + 1;
                params.push(Value::Real(hi));
                exif_checks.push(format!(
                    "((dpm_e.focal_length_mm > 0 AND dpm_e.focal_length_mm >= ?{lo_idx} AND dpm_e.focal_length_mm <= ?{hi_idx}) OR (dpm_e.focal_length_35mm > 0 AND dpm_e.focal_length_35mm >= ?{lo_idx} AND dpm_e.focal_length_35mm <= ?{hi_idx}))"
                ));
            }
            (Some(lo), None) => {
                let idx = params.len() + 1;
                params.push(Value::Real(lo));
                exif_checks.push(format!(
                    "((dpm_e.focal_length_mm > 0 AND dpm_e.focal_length_mm >= ?{idx}) OR (dpm_e.focal_length_35mm > 0 AND dpm_e.focal_length_35mm >= ?{idx}))"
                ));
            }
            (None, Some(hi)) => {
                let idx = params.len() + 1;
                params.push(Value::Real(hi));
                exif_checks.push(format!(
                    "((dpm_e.focal_length_mm > 0 AND dpm_e.focal_length_mm <= ?{idx}) OR (dpm_e.focal_length_35mm > 0 AND dpm_e.focal_length_35mm <= ?{idx}))"
                ));
            }
            (None, None) => {}
        }

        let (ap_min, ap_max) = match (req.aperture_min_f, req.aperture_max_f) {
            (Some(lo), Some(hi)) if (hi - lo).abs() < 0.1 => (Some(lo - 0.15), Some(hi + 0.15)),
            pair => pair,
        };
        if let Some(lo) = ap_min {
            let idx = params.len() + 1;
            params.push(Value::Real(lo));
            exif_checks.push(format!("dpm_e.aperture_f >= ?{idx}"));
        }
        if let Some(hi) = ap_max {
            let idx = params.len() + 1;
            params.push(Value::Real(hi));
            exif_checks.push(format!(
                "(dpm_e.aperture_f > 0 AND dpm_e.aperture_f <= ?{idx})"
            ));
        }

        if let Some(lo) = req.iso_min {
            let idx = params.len() + 1;
            params.push(Value::Integer(i64::from(lo)));
            exif_checks.push(format!("dpm_e.iso >= ?{idx}"));
        }
        if let Some(hi) = req.iso_max {
            let idx = params.len() + 1;
            params.push(Value::Integer(i64::from(hi)));
            exif_checks.push(format!("(dpm_e.iso > 0 AND dpm_e.iso <= ?{idx})"));
        }

        let (sh_min, sh_max) = match (req.shutter_speed_min_sec, req.shutter_speed_max_sec) {
            (Some(lo), Some(hi)) if lo > 0.0 && ((hi - lo).abs() / lo) < 0.05 => {
                (Some(lo * 0.85), Some(hi * 1.15))
            }
            (Some(lo), None) => (Some(lo * 0.97), None),
            (None, Some(hi)) => (None, Some(hi * 1.03)),
            pair => pair,
        };
        if let Some(lo) = sh_min {
            let idx = params.len() + 1;
            params.push(Value::Real(lo));
            exif_checks.push(format!("dpm_e.shutter_speed_sec >= ?{idx}"));
        }
        if let Some(hi) = sh_max {
            let idx = params.len() + 1;
            params.push(Value::Real(hi));
            exif_checks.push(format!(
                "(dpm_e.shutter_speed_sec > 0 AND dpm_e.shutter_speed_sec <= ?{idx})"
            ));
        }

        if !exif_checks.is_empty() {
            where_clauses.push(format!(
                "EXISTS (SELECT 1 FROM deterministic_photo_meta dpm_e WHERE dpm_e.asset_id = v.id AND {})",
                exif_checks.join(" AND ")
            ));
        }
    }

    if let Some(orientation) = req.orientation.as_deref().map(str::trim) {
        match orientation.to_ascii_lowercase().as_str() {
            "portrait" | "vertical" => {
                where_clauses
                    .push("(v.width > 0 AND v.height > 0 AND v.height > v.width)".to_string());
            }
            "landscape" | "horizontal" => {
                where_clauses
                    .push("(v.width > 0 AND v.height > 0 AND v.width > v.height)".to_string());
            }
            "square" => {
                where_clauses.push(
                    "(v.width > 0 AND v.height > 0 AND ABS(v.width - v.height) <= 0.05 * MAX(v.width, v.height))"
                        .to_string(),
                );
            }
            "panorama" | "panoramic" => {
                where_clauses.push(
                    "(v.width > 0 AND v.height > 0 AND v.width >= v.height * 2.1)".to_string(),
                );
            }
            _ => {}
        }
    }

    if let Some(geo_query) = req.geo_query.as_deref() {
        if let Some(expr) = build_geo_match_expr(geo_query, params) {
            where_clauses.push(expr);
        }
    }

    if let Some(exclude_geo) = req.exclude_geo_query.as_deref() {
        if let Some(expr) = build_geo_match_expr(exclude_geo, params) {
            where_clauses.push(format!("NOT {expr}"));
        }
    }

    if let Some(kind) = req.kind {
        let idx = params.len() + 1;
        params.push(Value::Text(kind.as_str().to_string()));
        if kind == AssetKind::RawJpgStack {
            // Include standalone RAW files (.CR3/.ARW/.NEF/.DNG ingested as kind='photo' with file_role='raw')
            // in addition to paired RAW+JPG stacks so "RAW photos" finds all RAW files.
            where_clauses.push(format!(
                "(v.kind = ?{idx} OR EXISTS (SELECT 1 FROM asset_files af_raw WHERE af_raw.asset_id = v.id AND af_raw.file_role = 'raw' AND af_raw.is_missing = 0))"
            ));
        } else {
            where_clauses.push(format!("v.kind = ?{idx}"));
        }
    }

    if let Some(exclude_kind) = req.exclude_kind {
        let idx = params.len() + 1;
        params.push(Value::Text(exclude_kind.as_str().to_string()));
        where_clauses.push(format!("v.kind != ?{idx}"));
    }

    if let Some(favorite) = req.favorite {
        let idx = params.len() + 1;
        params.push(Value::Integer(i64::from(favorite)));
        where_clauses.push(format!("v.is_favorite = ?{idx}"));
    }

    if let Some(date_from_ms) = req.date_from_ms {
        let idx = params.len() + 1;
        params.push(Value::Integer(date_from_ms));
        where_clauses.push(format!("v.effective_capture_at_ms >= ?{idx}"));
    }

    if let Some(date_to_ms) = req.date_to_ms {
        let idx = params.len() + 1;
        params.push(Value::Integer(date_to_ms));
        where_clauses.push(format!("v.effective_capture_at_ms <= ?{idx}"));
    }

    true
}

/// Builds the RBAC- and filter-scoped candidate asset set and `vision_embeddings` `RoaringBitmap`.
pub fn build_filtered_candidates(
    conn: &Connection,
    scope: &RbacScope,
    req: &SearchRequest,
    active_tier: AiTier,
) -> DbResult<FilteredSearchCandidates> {
    let mut params: Vec<Value> = vec![Value::Text(active_tier.as_str().to_string())];
    let mut where_clauses = Vec::new();
    if !append_deterministic_filters(scope, req, &mut params, &mut where_clauses) {
        return Ok(FilteredSearchCandidates::default());
    }

    // Nothing narrows the search (the common case: just typed words): skip collecting every
    // asset id in the library and take the vector slots of all visible assets straight from the
    // embeddings table.
    if matches!(scope, RbacScope::AdminAll) {
        let mut base_params: Vec<Value> = vec![Value::Text(active_tier.as_str().to_string())];
        let mut base_clauses = Vec::new();
        append_deterministic_filters(
            scope,
            &SearchRequest::default(),
            &mut base_params,
            &mut base_clauses,
        );
        if base_clauses == where_clauses && base_params == params {
            let mut stmt = conn.prepare(
                "SELECT ve.vector_id
                 FROM vision_embeddings ve
                 JOIN assets a ON a.id = ve.asset_id
                 WHERE ve.model_tier = ?1
                   AND a.deleted_at_ms IS NULL
                   AND a.is_hidden = 0",
            )?;
            let mut rows = stmt.query([active_tier.as_str()])?;
            let mut candidates = FilteredSearchCandidates {
                unrestricted: true,
                ..Default::default()
            };
            while let Some(row) = rows.next()? {
                let vector_id: i64 = row.get(0)?;
                if let Ok(vid) = u32::try_from(vector_id) {
                    candidates.vector_ids.insert(vid);
                }
            }
            return Ok(candidates);
        }
    }

    let sql = format!(
        "SELECT v.id, ve.vector_id
         FROM v_assets_effective v
         LEFT JOIN vision_embeddings ve
           ON ve.asset_id = v.id AND ve.model_tier = ?1
         WHERE {}",
        where_clauses.join(" AND ")
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut candidates = FilteredSearchCandidates::default();

    while let Some(row) = rows.next()? {
        let asset_id: String = row.get(0)?;
        let vector_id: Option<i64> = row.get(1)?;
        if !candidates.asset_ids.contains(&asset_id) {
            candidates.asset_ids.insert(asset_id);
        }
        if let Some(vid) = vector_id.and_then(|v| u32::try_from(v).ok()) {
            candidates.vector_ids.insert(vid);
        }
    }

    Ok(candidates)
}

/// Semantic retrieval only needs numeric slots. Avoid allocating a second
/// library-sized collection of UUID strings for every query.
pub fn filtered_vector_ids(
    conn: &Connection,
    scope: &RbacScope,
    req: &SearchRequest,
    tier: AiTier,
) -> DbResult<RoaringBitmap> {
    let mut args = vec![Value::Text(tier.as_str().into())];
    let mut filters = Vec::new();
    if !append_deterministic_filters(scope, req, &mut args, &mut filters) {
        return Ok(RoaringBitmap::new());
    }
    let sql = format!(
        "SELECT ve.vector_id FROM vision_embeddings ve
        JOIN v_assets_effective v ON v.id=ve.asset_id
        WHERE ve.model_tier=?1 AND {}",
        filters.join(" AND ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), |r| r.get::<_, u32>(0))?;
    Ok(rows.collect::<Result<RoaringBitmap, _>>()?)
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        ('\u{3040}'..='\u{30FF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
            || ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{AC00}'..='\u{D7AF}').contains(&c)
    })
}

/// Sanitizes arbitrary user text into a safe FTS5 `MATCH` query expression.
///
/// Each whitespace-separated token containing at least one alphanumeric character is quoted
/// as an FTS5 string literal (`"..."` with internal `"` escaped as `""`), preventing FTS5
/// operator/punctuation syntax errors. Pure alphanumeric tokens of length >= 2 use FTS5
/// prefix matching (`"..."*`) so partial words like `starb` match `Starbucks`.
fn sanitize_fts5_query(raw_query: &str) -> Option<String> {
    let mut terms = Vec::new();
    for token in raw_query.split_whitespace() {
        let cleaned: String = token.chars().filter(|&c| c != '\0').collect();
        if !cleaned.chars().any(char::is_alphanumeric) {
            continue;
        }
        let escaped = cleaned.replace('"', "\"\"");
        if cleaned.chars().count() >= 2 && cleaned.chars().all(char::is_alphanumeric) {
            terms.push(format!("\"{escaped}\"*"));
        } else {
            terms.push(format!("\"{escaped}\""));
        }
    }

    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

/// Runs an RBAC-scoped FTS5 `MATCH` query over `ocr_fts`, optionally restricted to `allowed_asset_ids`.
///
/// Returns `(asset_id, positive_relevance_score, snippet)` ordered best-match first.
pub fn search_ocr_fts(
    conn: &Connection,
    scope: &RbacScope,
    raw_query: &str,
    allowed_asset_ids: Option<&HashSet<String>>,
    limit: usize,
) -> DbResult<Vec<(String, f32, String)>> {
    search_ocr_inner(conn, scope, raw_query, allowed_asset_ids, None, limit)
}

/// Apply filters within SQLite, including in the CJK fallback. An OCR-only
/// request does not need a list of every photo or any vision embeddings.
pub fn filtered_ocr(
    conn: &Connection,
    scope: &RbacScope,
    query: &str,
    req: &SearchRequest,
    limit: usize,
) -> DbResult<Vec<(String, f32, String)>> {
    search_ocr_inner(conn, scope, query, None, Some(req), limit)
}

fn search_ocr_inner(
    conn: &Connection,
    scope: &RbacScope,
    raw_query: &str,
    allowed_asset_ids: Option<&HashSet<String>>,
    req: Option<&SearchRequest>,
    limit: usize,
) -> DbResult<Vec<(String, f32, String)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    if let Some(allowed) = allowed_asset_ids {
        if allowed.is_empty() {
            return Ok(Vec::new());
        }
    }
    let Some(fts_query) = sanitize_fts5_query(raw_query) else {
        return Ok(Vec::new());
    };

    let mut params: Vec<Value> = vec![Value::Text(fts_query)];
    let mut clauses = Vec::new();
    let source = if let Some(req) = req {
        if !append_deterministic_filters(scope, req, &mut params, &mut clauses) {
            return Ok(Vec::new());
        }
        "v_assets_effective"
    } else {
        clauses.push("v.deleted_at_ms IS NULL AND v.is_hidden=0".into());
        clauses.push(rbac_sql::folder_clause("v", scope, &mut params));
        "assets"
    };
    let filters = clauses.join(" AND ");
    let sql_limit = if allowed_asset_ids.is_some() {
        -1
    } else {
        i64::try_from(limit).unwrap_or(i64::MAX)
    };

    let sql = format!(
        "SELECT
            d.asset_id,
            bm25(ocr_fts) AS rank,
            snippet(ocr_fts, 1, '', '', '...', 12) AS snip
         FROM ocr_fts
         JOIN ocr_documents d ON d.rowid = ocr_fts.rowid
         JOIN {source} v ON v.id = d.asset_id
         WHERE ocr_fts MATCH ?1
           AND {filters}
         ORDER BY rank ASC, d.asset_id ASC LIMIT {sql_limit}"
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(params.iter()))?;
    let mut results = Vec::with_capacity(limit.min(64));

    while let Some(row) = rows.next()? {
        let asset_id: String = row.get(0)?;
        if let Some(allowed) = allowed_asset_ids {
            if !allowed.contains(&asset_id) {
                continue;
            }
        }
        let bm25_rank: f64 = row.get(1)?;
        let snippet: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
        // FTS5 bm25() returns negative scores (more negative = stronger match).
        let mag = (-bm25_rank).max(0.0);
        let score = ((mag + 0.1) / (mag + 1.0)) as f32;
        results.push((asset_id, score, snippet));
        if results.len() >= limit {
            break;
        }
    }

    // FTS5 unicode61 does not segment CJK characters without spaces; fall back to LIKE substring match.
    if results.is_empty() && contains_cjk(raw_query) {
        let trimmed = raw_query.trim();
        if !trimmed.is_empty() {
            let mut like_params = params;
            like_params[0] = Value::Text(format!("%{}%", escape_like_lower(trimmed)));
            let like_sql = format!(
                "SELECT d.asset_id, substr(d.full_text, 1, 160)
                 FROM ocr_documents d
                 JOIN {source} v ON v.id = d.asset_id
                 WHERE LOWER(d.full_text) LIKE ?1 ESCAPE '\\'
                   AND {filters}
                 ORDER BY d.asset_id ASC LIMIT {sql_limit}"
            );
            let mut like_stmt = conn.prepare(&like_sql)?;
            let mut like_rows = like_stmt.query(params_from_iter(like_params))?;
            while let Some(row) = like_rows.next()? {
                let asset_id: String = row.get(0)?;
                if let Some(allowed) = allowed_asset_ids {
                    if !allowed.contains(&asset_id) {
                        continue;
                    }
                }
                let snippet: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
                results.push((asset_id, 0.72, snippet));
                if results.len() >= limit {
                    break;
                }
            }
        }
    }

    Ok(results)
}

fn is_metadata_stop_word(tok: &str) -> bool {
    matches!(
        tok,
        "a" | "an"
            | "the"
            | "in"
            | "on"
            | "at"
            | "of"
            | "to"
            | "for"
            | "with"
            | "by"
            | "or"
            | "and"
            | "from"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "it"
            | "my"
            | "me"
            | "we"
            | "our"
            | "as"
            | "if"
            | "so"
            | "do"
            | "no"
            | "up"
            | "go"
    )
}

fn append_free_text_metadata_clauses(
    query: &str,
    params: &mut Vec<Value>,
    where_clauses: &mut Vec<String>,
) -> bool {
    let raw_tokens = tokenize_search_words(query);
    if raw_tokens.is_empty() {
        return false;
    }

    // Merge "iso" + "6400" into a single "iso6400" token so "iso 6400" matches dpm.iso cleanly.
    let mut tokens: Vec<String> = Vec::with_capacity(raw_tokens.len());
    let mut i = 0usize;
    while i < raw_tokens.len() {
        if raw_tokens[i] == "iso" {
            if let Some(next) = raw_tokens.get(i + 1) {
                if next.chars().all(|c| c.is_ascii_digit()) {
                    tokens.push(format!("iso{next}"));
                    i += 2;
                    continue;
                }
            }
        }
        tokens.push(raw_tokens[i].clone());
        i += 1;
    }

    // Strip English stop words and single-character noise so phrases like "a cat in the sun"
    // don't match every filename containing "a" or "in" while preserving EXIF codes, "R7", "AJ", etc.
    let meaningful: Vec<String> = tokens
        .into_iter()
        .filter(|t| {
            let is_exif = parse_focal_mm_token(t).is_some()
                || parse_aperture_f_token(t).is_some()
                || parse_iso_token(t).is_some()
                || parse_shutter_speed_token(t).is_some();
            if is_exif {
                return true;
            }
            if is_metadata_stop_word(t) {
                return false;
            }
            t.chars().count() >= 2 && t.chars().any(|c| c.is_alphanumeric())
        })
        .take(6)
        .collect();
    if meaningful.is_empty() {
        return false;
    }

    for tok in meaningful {
        let mut ors = Vec::new();
        if let Some(fl) = parse_focal_mm_token(&tok) {
            let lo_idx = params.len() + 1;
            params.push(Value::Real(fl - 0.6));
            let hi_idx = params.len() + 1;
            params.push(Value::Real(fl + 0.6));
            ors.push(format!(
                "EXISTS (SELECT 1 FROM deterministic_photo_meta dpm_q WHERE dpm_q.asset_id = v.id AND ((dpm_q.focal_length_mm > 0 AND dpm_q.focal_length_mm BETWEEN ?{lo_idx} AND ?{hi_idx}) OR (dpm_q.focal_length_35mm > 0 AND dpm_q.focal_length_35mm BETWEEN ?{lo_idx} AND ?{hi_idx})))"
            ));
        }
        if let Some(ap) = parse_aperture_f_token(&tok) {
            let lo_idx = params.len() + 1;
            params.push(Value::Real(ap - 0.15));
            let hi_idx = params.len() + 1;
            params.push(Value::Real(ap + 0.15));
            ors.push(format!(
                "EXISTS (SELECT 1 FROM deterministic_photo_meta dpm_a WHERE dpm_a.asset_id = v.id AND dpm_a.aperture_f BETWEEN ?{lo_idx} AND ?{hi_idx})"
            ));
        }
        if let Some(iso_val) = parse_iso_token(&tok) {
            let iso_idx = params.len() + 1;
            params.push(Value::Integer(iso_val));
            ors.push(format!(
                "EXISTS (SELECT 1 FROM deterministic_photo_meta dpm_i WHERE dpm_i.asset_id = v.id AND dpm_i.iso = ?{iso_idx})"
            ));
        }
        if let Some(shutter_sec) = parse_shutter_speed_token(&tok) {
            let lo_idx = params.len() + 1;
            params.push(Value::Real(shutter_sec * 0.85));
            let hi_idx = params.len() + 1;
            params.push(Value::Real(shutter_sec * 1.15));
            ors.push(format!(
                "EXISTS (SELECT 1 FROM deterministic_photo_meta dpm_s WHERE dpm_s.asset_id = v.id AND dpm_s.shutter_speed_sec BETWEEN ?{lo_idx} AND ?{hi_idx})"
            ));
        }

        // Match pure-alpha tokens on normalized word boundaries so tokens like "cat"/"art"/"water"
        // never substring-match unrelated words ("Vacation", "Art 025", "Waterfall").
        // Singularize common media plural nouns ("screenshots" -> "screenshot", "recordings" -> "recording").
        let normalized_tok = match tok.as_str() {
            "screenshots" => "screenshot".to_string(),
            "recordings" => "recording".to_string(),
            _ => tok.clone(),
        };
        let use_word_boundary = normalized_tok.chars().all(|c| c.is_ascii_alphabetic());
        let like_expr = |col: &str, p_idx: usize| -> String {
            if use_word_boundary {
                format!(
                    "({col} IS NOT NULL AND (' ' || REPLACE(REPLACE(REPLACE(REPLACE({col}, '/', ' '), '-', ' '), '_', ' '), '.', ' ') || ' ') LIKE ?{p_idx} ESCAPE '\\')"
                )
            } else {
                contains_text(col, p_idx)
            }
        };

        let idx = params.len() + 1;
        if use_word_boundary {
            params.push(Value::Text(format!(
                "% {} %",
                escape_like_lower(&normalized_tok)
            )));
        } else {
            params.push(Value::Text(format!(
                "%{}%",
                escape_like_lower(&normalized_tok)
            )));
        }
        ors.push(like_expr("v.effective_title", idx));
        ors.push(like_expr("v.effective_description", idx));
        ors.push(like_expr("v.camera_model", idx));
        ors.push(like_expr("v.effective_geo_city", idx));
        ors.push(like_expr("v.effective_geo_admin1", idx));
        ors.push(like_expr("v.effective_geo_country", idx));
        ors.push(like_expr("v.effective_geo_country_code", idx));
        ors.push(like_expr("v.camera_make", idx));
        ors.push(like_expr("v.lens_model", idx));
        ors.push(format!(
            "v.folder_id IN (SELECT id FROM folders WHERE {})",
            like_expr("name", idx)
        ));
        ors.push(format!(
            "EXISTS (SELECT 1 FROM asset_files afq WHERE afq.asset_id = v.id AND {})",
            like_expr("afq.rel_path", idx)
        ));
        if let Some(alt) = geo_synonym_variant(&tok) {
            let alt_idx = params.len() + 1;
            params.push(Value::Text(format!("%{}%", escape_like_lower(alt))));
            ors.push(format!(
                "v.folder_id IN (SELECT id FROM folders WHERE name LIKE ?{alt_idx} ESCAPE '\\')"
            ));
            ors.push(format!(
                "EXISTS (SELECT 1 FROM asset_files afqa WHERE afqa.asset_id = v.id AND afqa.rel_path LIKE ?{alt_idx} ESCAPE '\\')"
            ));
        }
        let tag_word_idx = params.len() + 1;
        params.push(Value::Text(format!("% {} %", escape_like_lower(&tok))));
        // Match only non-AI (user/manual) tags on word boundaries so short tokens like "cat" or
        // "rain" never substring-match "vacation"/"portrait" and AI auto-tags never outrank SigLIP2.
        ors.push(format!(
            "EXISTS (SELECT 1 FROM media_tags mtq WHERE mtq.asset_id = v.id AND mtq.state = 'active' AND mtq.source != 'ai' AND (' ' || REPLACE(REPLACE(LOWER(mtq.tag), '-', ' '), '_', ' ') || ' ') LIKE ?{tag_word_idx} ESCAPE '\\')"
        ));
        ors.push(format!(
            "EXISTS (SELECT 1 FROM faces fq JOIN people pq ON pq.id = fq.person_id WHERE fq.asset_id = v.id AND fq.ignored=0 AND pq.is_hidden = 0 AND {})",
            like_expr("pq.name", idx)
        ));

        where_clauses.push(format!("({})", ors.join(" OR ")));
    }

    true
}

/// Returns RBAC-scoped asset IDs matching free-text deterministic metadata (camera make/model,
/// lens, focal length, aperture, ISO, folder/filename, title, tags, and named people) for
/// hybrid search fusion.
pub fn search_metadata_matches(
    conn: &Connection,
    scope: &RbacScope,
    req: &SearchRequest,
    raw_query: &str,
    limit: usize,
) -> DbResult<Vec<String>> {
    if limit == 0 || raw_query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut params: Vec<Value> = Vec::new();
    let mut where_clauses = Vec::new();
    if !append_deterministic_filters(scope, req, &mut params, &mut where_clauses) {
        return Ok(Vec::new());
    }
    if !append_free_text_metadata_clauses(raw_query, &mut params, &mut where_clauses) {
        return Ok(Vec::new());
    }

    let limit_idx = params.len() + 1;
    params.push(Value::Integer(limit.min(12_001) as i64));

    let sql = format!(
        "SELECT v.id
         FROM v_assets_effective v
         WHERE {}
         ORDER BY v.effective_capture_at_ms DESC, v.id DESC
         LIMIT ?{limit_idx}",
        where_clauses.join(" AND ")
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params), |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Lists distinct camera models and lens models visible within `scope` for AI chat router context.
pub fn list_distinct_gear(
    conn: &Connection,
    scope: &RbacScope,
) -> DbResult<(Vec<String>, Vec<String>)> {
    let mut params_c: Vec<Value> = Vec::new();
    let folder_c = rbac_sql::folder_clause("a", scope, &mut params_c);
    let cam_sql = format!(
        "SELECT TRIM(dpm.camera_model) AS cam
         FROM deterministic_photo_meta dpm
         JOIN assets a ON a.id = dpm.asset_id
         WHERE a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND {folder_c}
           AND dpm.camera_model IS NOT NULL
           AND TRIM(dpm.camera_model) != ''
         GROUP BY cam
         ORDER BY COUNT(*) DESC, cam ASC
         LIMIT 25"
    );
    let mut cam_stmt = conn.prepare(&cam_sql)?;
    let cameras = cam_stmt
        .query_map(params_from_iter(params_c), |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;

    let mut params_l: Vec<Value> = Vec::new();
    let folder_l = rbac_sql::folder_clause("a", scope, &mut params_l);
    let lens_sql = format!(
        "SELECT TRIM(dpm.lens_model) AS lens
         FROM deterministic_photo_meta dpm
         JOIN assets a ON a.id = dpm.asset_id
         WHERE a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND {folder_l}
           AND dpm.lens_model IS NOT NULL
           AND TRIM(dpm.lens_model) != ''
         GROUP BY lens
         ORDER BY COUNT(*) DESC, lens ASC
         LIMIT 30"
    );
    let mut lens_stmt = conn.prepare(&lens_sql)?;
    let lenses = lens_stmt
        .query_map(params_from_iter(params_l), |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;

    Ok((cameras, lenses))
}

/// RBAC-scoped overview of visible library contents for conversational AI grounding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryChatSummary {
    pub total_assets: i64,
    pub favorite_count: i64,
    pub kind_counts: Vec<(String, i64)>,
    pub date_range: Option<(String, String)>,
    pub folders: Vec<(String, i64)>,
    pub top_tags: Vec<String>,
    pub person_counts: Vec<(String, i64)>,
    pub camera_counts: Vec<(String, i64)>,
    pub lens_counts: Vec<(String, i64)>,
    pub top_places: Vec<(String, i64)>,
    pub year_counts: Vec<(String, i64)>,
    pub top_months: Vec<(String, i64)>,
}

/// The common search path reads one row per combination of folder, kind and
/// equipment, regardless of how many photos in a burst share those values.
pub fn quick_chat_summary(conn: &Connection, scope: &RbacScope) -> DbResult<LibraryChatSummary> {
    let mut args = Vec::new();
    let folders = rbac_sql::folder_clause("c", scope, &mut args);
    let sql=format!("SELECT coalesce(nullif(trim(f.name),''),'Library'),c.kind,c.camera,c.lens,c.items,c.favorites
        FROM chat_facets c JOIN folders f ON f.id=c.folder_id WHERE {folders} AND c.items>0");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(args))?;
    let mut result = LibraryChatSummary::default();
    let mut facets: [std::collections::HashMap<String, i64>; 4] = Default::default();
    while let Some(row) = rows.next()? {
        let count: i64 = row.get(4)?;
        result.total_assets += count;
        result.favorite_count += row.get::<_, i64>(5)?;
        for (i, map) in facets.iter_mut().enumerate() {
            let text: String = row.get(i)?;
            if !text.is_empty() {
                *map.entry(text).or_default() += count;
            }
        }
    }
    let [folders, kinds, cameras, lenses] = facets;
    let top = |map: std::collections::HashMap<String, i64>, limit| {
        let mut pairs = map.into_iter().collect::<Vec<_>>();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        pairs.truncate(limit);
        pairs
    };
    result.folders = top(folders, 20);
    result.kind_counts = top(kinds, 20);
    result.camera_counts = top(cameras, 30);
    result.lens_counts = top(lenses, 30);
    Ok(result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarPeriod {
    Year,
    Month,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatMedia {
    All,
    Photos,
    Videos,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PeakPeriod {
    pub label: String,
    pub count: i64,
    pub tied: bool,
}

/// Rank the full visible calendar, including years outside the recent overview.
/// Use the same effective dates and client offset as a date-filtered chat search.
pub fn peak_chat_period(
    conn: &Connection,
    scope: &RbacScope,
    period: CalendarPeriod,
    media: ChatMedia,
    offset_minutes: i32,
) -> DbResult<Option<PeakPeriod>> {
    let format = match period {
        CalendarPeriod::Year => "%Y",
        CalendarPeriod::Month => "%Y-%m",
    };
    let kind = match media {
        ChatMedia::All => "1",
        ChatMedia::Photos => "v.kind <> 'video'",
        ChatMedia::Videos => "v.kind = 'video'",
    };
    let mut params = vec![Value::Integer(i64::from(offset_minutes) * 60_000)];
    let allowed = rbac_sql::folder_clause("v", scope, &mut params);
    // Keep milliseconds for captures immediately before midnight and before 1970.
    let mut stmt = conn.prepare(&format!(
        "SELECT strftime('{format}', (v.effective_capture_at_ms + ?1) / 1000.0, 'unixepoch') AS bucket, COUNT(*) AS n
         FROM v_assets_effective v
         WHERE v.deleted_at_ms IS NULL AND v.is_hidden=0 AND {allowed} AND {kind}
         GROUP BY bucket HAVING bucket IS NOT NULL
         ORDER BY n DESC, bucket DESC LIMIT 2"
    ))?;
    let mut rows = stmt.query(params_from_iter(params))?;
    let Some(first) = rows.next()? else {
        return Ok(None);
    };
    let label = first.get(0)?;
    let count: i64 = first.get(1)?;
    let tied = rows.next()?.map(|r| r.get::<_, i64>(1)).transpose()? == Some(count);
    Ok(Some(PeakPeriod { label, count, tied }))
}

/// Select the first event beneath a year, or the only folder for a
/// shallower path. Imported paths can have either style of separator.
fn chat_collection<'a>(path: &'a str, root: &'a str) -> &'a str {
    let mut parts = path.split(['/', '\\']);
    let first = parts.next().unwrap_or_default();
    let Some(second) = parts.next().filter(|_| !first.is_empty()) else {
        return root;
    };
    if !second.is_empty() && parts.next().is_some() {
        second
    } else {
        first
    }
}

fn chat_collections(conn: &Connection, scope: &RbacScope) -> DbResult<Vec<(String, i64)>> {
    // Keep a single count per distinct label. Adjacent rows for a Live
    // Photo or a RAW pair must count once for each collection it appears in.
    let mut args = Vec::new();
    let visible = rbac_sql::folder_clause("a", scope, &mut args);
    // Both orders keep each asset's files adjacent. Use the folder/capture
    // index for restricted profiles so SQLite needn't sort their entire list.
    let order = match scope {
        RbacScope::AdminAll => "a.rowid",
        RbacScope::RestrictedFolders(_) => "a.folder_id, a.capture_at_ms DESC, a.id DESC",
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT a.rowid, af.rel_path, COALESCE(NULLIF(TRIM(f.name), ''), 'Library')
         FROM assets a JOIN asset_files af ON af.asset_id=a.id
         LEFT JOIN folders f ON f.id=a.folder_id
         WHERE a.deleted_at_ms IS NULL AND a.is_hidden=0 AND {visible}
         ORDER BY {order}"
    ))?;
    let mut rows = stmt.query(params_from_iter(args))?;
    let mut groups = HashMap::<String, (i64, i64)>::new();
    while let Some(row) = rows.next()? {
        let asset: i64 = row.get(0)?;
        let text = |column| {
            row.get_ref(column)?.as_str().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    column,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        };
        let label = chat_collection(text(1)?, text(2)?);
        if let Some((last, n)) = groups.get_mut(label) {
            if *last != asset {
                *last = asset;
                *n += 1;
            }
        } else {
            groups.insert(label.to_owned(), (asset, 1));
        }
    }

    // A library can have a different subdirectory for every import.
    // Retain only the best twenty while draining the map.
    use std::{cmp::Reverse, collections::BinaryHeap};
    let mut top = BinaryHeap::with_capacity(20);
    for (name, (_, count)) in groups {
        let entry = (Reverse(count), name);
        if top.len() == 20 {
            if top.peek().is_some_and(|worst| entry >= *worst) {
                continue;
            }
            top.pop();
        }
        top.push(entry);
    }
    Ok(top
        .into_sorted_vec()
        .into_iter()
        .map(|(Reverse(count), name)| (name, count))
        .collect())
}

/// Each level includes everything needed by the preceding levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChatDetail {
    People,
    Collections,
    Full,
}

/// Computes an RBAC-scoped summary of the visible library (total count, favorites, media kinds,
/// capture date span, busiest months/years, top subfolder/event groups, GPS places, cameras/lenses,
/// active tags, and named people with photo counts).
pub fn load_library_chat_summary(
    conn: &Connection,
    scope: &RbacScope,
) -> DbResult<LibraryChatSummary> {
    load_chat_details(conn, scope, ChatDetail::Full, None)
}

/// Requests answered directly need only the visible people and collections
/// used in the reply and its follow-up suggestions. Preserve the complete
/// context for prompts sent to a model. Callers may pass a smaller overview
/// only for the same folder scope and library generation.
pub fn load_chat_details(
    conn: &Connection,
    scope: &RbacScope,
    detail: ChatDetail,
    prior: Option<(ChatDetail, LibraryChatSummary)>,
) -> DbResult<LibraryChatSummary> {
    // Counts by type, lens and camera already follow visibility, metadata
    // edits and favorite changes in chat_facets. Only gather the additional
    // information needed for a library overview here.
    let (ready, mut basic) = if let Some((loaded, summary)) = prior {
        (Some(loaded), summary)
    } else {
        (None, quick_chat_summary(conn, scope)?)
    };
    if basic.total_assets == 0 || ready >= Some(detail) {
        return Ok(basic);
    }

    if ready.is_none() {
        basic.person_counts = chat_person_counts(conn, scope)?;
    }
    // A person count needs neither paths nor places. Avoid building a map
    // of every distinct event folder just to suggest one of them.
    if detail == ChatDetail::People {
        // Quick facets only have display names for watched roots, which
        // need not occur in a photo path. Do not suggest those as events.
        basic.folders.clear();
        return Ok(basic);
    }
    if ready < Some(ChatDetail::Collections) {
        basic.folders = chat_collections(conn, scope)?;
        basic.top_places = chat_top_places(conn, scope)?;
    }
    if detail == ChatDetail::Collections {
        return Ok(basic);
    }

    // Top active tags.
    let mut params_tag: Vec<Value> = Vec::new();
    let folder_tag = rbac_sql::folder_clause("a", scope, &mut params_tag);
    let tags_sql = format!(
        "SELECT TRIM(mt.tag) AS tag
         FROM media_tags mt
         JOIN assets a ON a.id = mt.asset_id
         WHERE a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND {folder_tag}
           AND mt.state = 'active'
           AND TRIM(mt.tag) != ''
         GROUP BY LOWER(TRIM(mt.tag))
         ORDER BY COUNT(DISTINCT a.id) DESC, tag ASC
         LIMIT 15"
    );
    let mut tags_stmt = conn.prepare(&tags_sql)?;
    let top_tags = tags_stmt
        .query_map(params_from_iter(params_tag), |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;

    // One pass over capture dates supplies the range, the twelve most
    // recent years, and the twelve busiest months. Keep the grouping in
    // SQLite so no individual photo records need to be retained.
    let mut params = Vec::new();
    let allowed = rbac_sql::folder_clause("v", scope, &mut params);
    let mut calendar = conn.prepare(&format!(
        "SELECT strftime('%Y-%m', v.effective_capture_at_ms / 1000, 'unixepoch') AS ym,
                COUNT(*),
                strftime('%Y-%m-%d', MIN(v.effective_capture_at_ms) / 1000, 'unixepoch'),
                strftime('%Y-%m-%d', MAX(v.effective_capture_at_ms) / 1000, 'unixepoch')
         FROM v_assets_effective v
         WHERE v.deleted_at_ms IS NULL AND v.is_hidden = 0 AND {allowed}
           AND v.effective_capture_at_ms IS NOT NULL
         GROUP BY ym ORDER BY ym ASC"
    ))?;
    let mut months = calendar.query(params_from_iter(params))?;
    let mut years = std::collections::BTreeMap::<String, i64>::new();
    let mut top_months = Vec::new();
    let mut date_range: Option<(String, String)> = None;
    while let Some(row) = months.next()? {
        // Out-of-range imported times return NULL from SQLite strftime().
        let Some(month) = row.get::<_, Option<String>>(0)? else {
            continue;
        };
        let count = row.get::<_, i64>(1)?;
        *years.entry(month[..4].to_owned()).or_default() += count;
        top_months.push((month, count));
        if let Some((_, last)) = &mut date_range {
            *last = row.get(3)?;
        } else {
            date_range = Some((row.get(2)?, row.get(3)?));
        }
    }
    let year_counts = years.into_iter().rev().take(12).collect();
    top_months.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    top_months.truncate(12);
    Ok(LibraryChatSummary {
        date_range,
        top_tags,
        year_counts,
        top_months,
        ..basic
    })
}

fn chat_person_counts(conn: &Connection, scope: &RbacScope) -> DbResult<Vec<(String, i64)>> {
    // Visible named people with distinct asset counts (always exclude hidden people).
    let mut params_p: Vec<Value> = Vec::new();
    let folder_p = rbac_sql::folder_clause("a", scope, &mut params_p);
    let people_sql = format!(
        "SELECT TRIM(p.name) AS pname, COUNT(DISTINCT a.rowid) AS cnt
         FROM people p
         JOIN faces fc ON fc.person_id = p.id AND fc.ignored = 0
         JOIN assets a ON a.id = fc.asset_id
         WHERE a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND p.is_hidden = 0
           AND {folder_p}
           AND p.name IS NOT NULL
           AND TRIM(p.name) != ''
         GROUP BY p.id
         ORDER BY cnt DESC, pname ASC
         LIMIT 25"
    );
    let mut people_stmt = conn.prepare(&people_sql)?;
    let person_counts = people_stmt
        .query_map(params_from_iter(params_p), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(person_counts)
}

fn chat_top_places(conn: &Connection, scope: &RbacScope) -> DbResult<Vec<(String, i64)>> {
    // Top GPS reverse-geocoded places.
    let mut params_geo: Vec<Value> = Vec::new();
    let folder_geo = rbac_sql::folder_clause("v", scope, &mut params_geo);
    let places_sql = format!(
        "SELECT
             CASE
                 WHEN NULLIF(TRIM(v.effective_geo_city), '') IS NOT NULL
                      AND NULLIF(TRIM(v.effective_geo_country), '') IS NOT NULL
                     THEN TRIM(v.effective_geo_city) || ', ' || TRIM(v.effective_geo_country)
                 WHEN NULLIF(TRIM(v.effective_geo_city), '') IS NOT NULL
                     THEN TRIM(v.effective_geo_city)
                 ELSE TRIM(v.effective_geo_country)
             END AS place,
             COUNT(*) AS cnt
         FROM v_assets_effective v
         WHERE v.deleted_at_ms IS NULL
           AND v.is_hidden = 0
           AND {folder_geo}
           AND (NULLIF(TRIM(v.effective_geo_city), '') IS NOT NULL
                OR NULLIF(TRIM(v.effective_geo_country), '') IS NOT NULL)
         GROUP BY place
         ORDER BY cnt DESC, place ASC
         LIMIT 15"
    );
    let mut places_stmt = conn.prepare(&places_sql)?;
    let top_places = places_stmt
        .query_map(params_from_iter(params_geo), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(top_places)
}

/// Lists active, RBAC-scoped assets matching deterministic metadata filters (`sql_only` / `filters` mode).
///
/// Returns `(items, total_count)`.
pub fn list_sql_filtered_assets(
    conn: &Connection,
    scope: &RbacScope,
    req: &SearchRequest,
) -> DbResult<(Vec<AssetSummary>, i64)> {
    let page = sql_search_page(conn, scope, req, None)?;
    Ok((page.items, page.total))
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SearchAfter {
    keys: [f64; 3],
    capture: i64,
    id: String,
}
#[derive(Default)]
pub struct SqlSearchPage {
    pub items: Vec<AssetSummary>,
    pub total: i64,
    pub after: Option<SearchAfter>,
}

/// Text and place predicates can inspect several fields and file paths per
/// photo. Count once and keep just the best page of capture keys. A window
/// count would buffer the matching rows in SQLite's in-memory temp store.
fn capture_search_page(
    conn: &Connection,
    scope: &RbacScope,
    filter: &str,
    params: &[Value],
    after: Option<&SearchAfter>,
    limit: usize,
    oldest_first: bool,
) -> DbResult<SqlSearchPage> {
    let mut keys = std::collections::BTreeSet::<(i64, String)>::new();
    let mut total = 0_i64;
    let mut more = false;
    let mut stmt = conn.prepare(&format!(
        "SELECT v.effective_capture_at_ms,v.id FROM v_assets_effective v WHERE {filter}"
    ))?;
    let mut rows = stmt.query(params_from_iter(params))?;
    while let Some(row) = rows.next()? {
        total += 1;
        let key = (row.get::<_, i64>(0)?, row.get::<_, String>(1)?);
        if let Some(cursor) = after {
            let cmp = (key.0, &key.1).cmp(&(cursor.capture, &cursor.id));
            let beyond = if oldest_first {
                cmp.is_gt()
            } else {
                cmp.is_lt()
            };
            if !beyond {
                continue;
            }
        }
        if keys.len() == limit {
            more = true;
            if oldest_first {
                if keys.last().is_some_and(|last| last <= &key) {
                    continue;
                }
                keys.pop_last();
            } else {
                if keys.first().is_some_and(|first| first >= &key) {
                    continue;
                }
                keys.pop_first();
            }
        }
        keys.insert(key);
    }
    let mut ids: Vec<_> = keys.into_iter().map(|(_, id)| id).collect();
    if !oldest_first {
        ids.reverse();
    }
    let mut summaries = load_asset_summaries_by_ids(conn, scope, &ids)?;
    let items: Vec<_> = ids.iter().filter_map(|id| summaries.remove(id)).collect();
    let after = items.last().filter(|_| more).map(|asset| SearchAfter {
        keys: [0.0; 3],
        capture: asset.capture_at_ms,
        id: asset.id.clone(),
    });
    Ok(SqlSearchPage {
        items,
        total,
        after,
    })
}

pub fn sql_search_page(
    conn: &Connection,
    scope: &RbacScope,
    req: &SearchRequest,
    after: Option<&SearchAfter>,
) -> DbResult<SqlSearchPage> {
    let mut params: Vec<Value> = Vec::new();
    let mut where_clauses = Vec::new();
    if !append_deterministic_filters(scope, req, &mut params, &mut where_clauses) {
        return Ok(SqlSearchPage::default());
    }

    if let Some(query) = req.query.as_deref() {
        let trimmed = query.trim();
        if !trimmed.is_empty()
            && !append_free_text_metadata_clauses(trimmed, &mut params, &mut where_clauses)
        {
            return Ok(SqlSearchPage::default());
        }
    }

    // A concurrent favorite, trash or metadata edit must not split the
    // total, page cursor and visible items across two library versions.
    // Reuse any caller's existing snapshot.
    let snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let conn = snapshot.as_deref().unwrap_or(conn);
    let mut where_sql = where_clauses.join(" AND ");
    let limit = req
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    let offset = if after.is_some() {
        0
    } else {
        req.offset.unwrap_or(0)
    };

    let sort = req
        .sort_by
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if offset == 0
        && matches!(sort.as_str(), "" | "capture_desc" | "capture_asc")
        && [
            req.query.as_deref(),
            req.geo_query.as_deref(),
            req.exclude_geo_query.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|text| !text.trim().is_empty())
    {
        return capture_search_page(
            conn,
            scope,
            &where_sql,
            &params,
            after,
            limit as usize,
            sort == "capture_asc",
        );
    }

    let count_sql = format!("SELECT COUNT(*) FROM v_assets_effective v WHERE {where_sql}");
    let total_count: i64 =
        conn.query_row(&count_sql, params_from_iter(&params), |row| row.get(0))?;

    if total_count == 0 {
        return Ok(SqlSearchPage::default());
    }

    // Express the numeric keys in descending order so a single tuple
    // comparison preserves the order at ties. Unknown EXIF sorts last.
    let mut keys = ["0".to_string(), "0".to_string(), "0".to_string()];
    let field = match sort.as_str() {
        "focal_asc" | "focal_desc" => {
            Some("COALESCE(NULLIF(dpm_s.focal_length_mm,0),NULLIF(dpm_s.focal_length_35mm,0))")
        }
        "iso_asc" | "iso_desc" => Some("dpm_s.iso"),
        "aperture_asc" => Some("dpm_s.aperture_f"),
        "shutter_asc" | "shutter_desc" => Some("dpm_s.shutter_speed_sec"),
        "duration_desc" => Some("v.effective_duration_ms"),
        _ => None,
    };
    let numeric = field.is_some() || sort == "best";
    if let Some(col) = field {
        let sign = if sort.ends_with("_asc") { "-" } else { "" };
        keys[0] = format!("CASE WHEN {col}>0 THEN 1 ELSE 0 END");
        keys[1] = format!("CASE WHEN {col}>0 THEN {sign}({col}) ELSE 0 END");
    } else if sort == "best" {
        keys = [
            "v.is_favorite".into(),
            "COALESCE(v.effective_rating,0)".into(),
            "CASE WHEN dpm_s.aperture_f>0 THEN -dpm_s.aperture_f ELSE -99.0 END".into(),
        ];
    }
    let (direction, cmp) = if sort == "capture_asc" {
        ("ASC", ">")
    } else {
        ("DESC", "<")
    };
    let order = if numeric {
        "k0 DESC,k1 DESC,k2 DESC,"
    } else {
        ""
    };
    if let Some(tail) = after {
        let mut columns = Vec::new();
        if numeric {
            columns.extend(keys.iter().cloned());
            params.extend(tail.keys.iter().map(|k| Value::Real(*k)));
        }
        columns.extend(["v.effective_capture_at_ms".to_string(), "v.id".to_string()]);
        params.extend([Value::Integer(tail.capture), Value::Text(tail.id.clone())]);
        let args = (params.len() - columns.len() + 1..=params.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        where_sql.push_str(&format!(" AND ({}) {cmp} ({args})", columns.join(",")));
    }
    let limit_idx = params.len() + 1;
    params.push(Value::Integer(i64::from(limit) + 1));
    let offset_idx = params.len() + 1;
    params.push(Value::Integer(i64::from(offset)));
    let [k0, k1, k2] = keys;
    let join = if numeric {
        "LEFT JOIN deterministic_photo_meta dpm_s ON dpm_s.asset_id=v.id"
    } else {
        ""
    };
    let sql = format!(
        "SELECT {ASSET_SUMMARY_COLUMNS},{k0} AS k0,{k1} AS k1,{k2} AS k2
        FROM v_assets_effective v {join}
        WHERE {where_sql} ORDER BY {order} v.effective_capture_at_ms {direction},v.id {direction}
        LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let n = stmt.column_count() - 3;
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut items = Vec::new();
    let mut tail = None;
    while let Some(row) = rows.next()? {
        if items.len() >= limit as usize {
            return Ok(SqlSearchPage {
                items,
                total: total_count,
                after: tail,
            });
        }
        let asset = row_to_asset_summary(row)?;
        if items.len() + 1 == limit as usize {
            tail = Some(SearchAfter {
                keys: [row.get(n)?, row.get(n + 1)?, row.get(n + 2)?],
                capture: asset.capture_at_ms,
                id: asset.id.clone(),
            });
        }
        items.push(asset);
    }
    Ok(SqlSearchPage {
        items,
        total: total_count,
        after: None,
    })
}

/// Loads RBAC-scoped `AssetSummary` records for a list of `asset_ids`.
///
/// Deleted, hidden, or out-of-scope assets are omitted.
pub fn load_asset_summaries_by_ids(
    conn: &Connection,
    scope: &RbacScope,
    asset_ids: &[String],
) -> DbResult<HashMap<String, AssetSummary>> {
    if asset_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut unique_ids: Vec<&str> = Vec::with_capacity(asset_ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(asset_ids.len());
    for id in asset_ids {
        if seen.insert(id.as_str()) {
            unique_ids.push(id.as_str());
        }
    }

    let mut map = HashMap::with_capacity(unique_ids.len());
    for chunk in unique_ids.chunks(400) {
        let mut params: Vec<Value> = Vec::with_capacity(chunk.len());
        let mut placeholders = Vec::with_capacity(chunk.len());
        for (idx, id) in chunk.iter().enumerate() {
            params.push(Value::Text((*id).to_string()));
            placeholders.push(format!("?{}", idx + 1));
        }
        let rbac_clause = rbac_sql::folder_clause("v", scope, &mut params);
        let sql = format!(
            "SELECT {ASSET_SUMMARY_COLUMNS}
             FROM v_assets_effective v
             WHERE v.id IN ({})
               AND v.deleted_at_ms IS NULL
               AND v.is_hidden = 0
               AND {rbac_clause}",
            placeholders.join(", ")
        );

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), row_to_asset_summary)?;
        for row in rows {
            let summary = row?;
            map.insert(summary.id.clone(), summary);
        }
    }

    Ok(map)
}

/// Sortable capture & EXIF fields used to honor `sort_by` in Hybrid, Semantic, and OCR search modes.
#[derive(Debug, Clone, Copy, Default)]
pub struct AssetSortKey {
    pub capture_at_ms: i64,
    pub is_favorite: bool,
    pub rating: i64,
    pub duration_ms: Option<i64>,
    pub focal_length_mm: Option<f64>,
    pub aperture_f: Option<f64>,
    pub iso: Option<i64>,
    pub shutter_speed_sec: Option<f64>,
}

/// Loads RBAC-scoped sort keys for a set of matched `asset_ids`.
pub fn load_asset_sort_keys(
    conn: &Connection,
    scope: &RbacScope,
    asset_ids: &[String],
) -> DbResult<HashMap<String, AssetSortKey>> {
    if asset_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut unique_ids: Vec<&str> = Vec::with_capacity(asset_ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(asset_ids.len());
    for id in asset_ids {
        if seen.insert(id.as_str()) {
            unique_ids.push(id.as_str());
        }
    }

    let mut map = HashMap::with_capacity(unique_ids.len());
    for chunk in unique_ids.chunks(400) {
        let mut params: Vec<Value> = Vec::with_capacity(chunk.len());
        let mut placeholders = Vec::with_capacity(chunk.len());
        for (idx, id) in chunk.iter().enumerate() {
            params.push(Value::Text((*id).to_string()));
            placeholders.push(format!("?{}", idx + 1));
        }
        let rbac_clause = rbac_sql::folder_clause("v", scope, &mut params);
        let sql = format!(
            "SELECT v.id, v.effective_capture_at_ms,
                    v.is_favorite, COALESCE(v.effective_rating, 0), v.effective_duration_ms,
                    COALESCE(NULLIF(dpm.focal_length_mm, 0), NULLIF(dpm.focal_length_35mm, 0)),
                    dpm.aperture_f, dpm.iso, dpm.shutter_speed_sec
             FROM v_assets_effective v
             LEFT JOIN deterministic_photo_meta dpm ON dpm.asset_id = v.id
             WHERE v.id IN ({})
               AND v.deleted_at_ms IS NULL
               AND v.is_hidden = 0
               AND {rbac_clause}",
            placeholders.join(", ")
        );

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                AssetSortKey {
                    capture_at_ms: row.get::<_, i64>(1)?,
                    is_favorite: row.get::<_, i64>(2)? != 0,
                    rating: row.get::<_, i64>(3)?,
                    duration_ms: row.get::<_, Option<i64>>(4)?.filter(|v| *v > 0),
                    focal_length_mm: row.get::<_, Option<f64>>(5)?.filter(|v| *v > 0.0),
                    aperture_f: row.get::<_, Option<f64>>(6)?.filter(|v| *v > 0.0),
                    iso: row.get::<_, Option<i64>>(7)?.filter(|v| *v > 0),
                    shutter_speed_sec: row.get::<_, Option<f64>>(8)?.filter(|v| *v > 0.0),
                },
            ))
        })?;
        for row in rows {
            let (id, key) = row?;
            map.insert(id, key);
        }
    }

    Ok(map)
}

#[cfg(test)]
mod facet_tests {
    use super::*;
    #[test]
    fn favorite_page_keeps_its_count_when_an_edit_commits_mid_read() -> DbResult<()> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("library.db");
        let mut db = Connection::open(&path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
             VALUES('album','Album','/test',1,1);
             INSERT INTO assets(id,folder_id,kind,capture_at_ms,is_favorite,created_at_ms,updated_at_ms)
             VALUES('a','album','photo',10,1,1,1), ('b','album','photo',20,1,1,1);",
        )?;

        // Trigger the other connection from inside the count so the race
        // is deterministic and needs neither a sleep nor a thread barrier.
        let edited = AtomicBool::new(false);
        db.create_scalar_function(
            "edit_during_read",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            move |_| {
                if !edited.swap(true, Ordering::Relaxed) {
                    let writer = Connection::open(&path)?;
                    writer.execute("UPDATE assets SET is_favorite=0 WHERE id='b'", [])?;
                }
                Ok(true)
            },
        )?;
        db.execute_batch(
            "CREATE TEMP VIEW v_assets_effective AS
             SELECT v.* FROM main.v_assets_effective v WHERE edit_during_read(v.id)",
        )?;
        let query = SearchRequest {
            favorite: Some(true),
            ..Default::default()
        };
        let first = sql_search_page(&db, &RbacScope::AdminAll, &query, None)?;
        assert_eq!(first.total, 2);
        assert_eq!(first.items.len(), 2);
        assert!(db.is_autocommit());

        // A subsequent search sees the edit. A caller's own transaction
        // must be preserved, not committed or rolled back by paging.
        let caller = db.transaction()?;
        let second = sql_search_page(&caller, &RbacScope::AdminAll, &query, None)?;
        assert_eq!(second.total, 1);
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].id, "a");
        caller.commit()?;
        Ok(())
    }

    #[test]
    fn text_pages_match_scoped_sql_in_both_directions() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
            VALUES('f','Samples','/f',1,1),('p','Hawaii','/p',1,1);
            WITH RECURSIVE seq(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM seq WHERE i<1023)
            INSERT INTO assets(id,folder_id,kind,capture_at_ms,is_hidden,deleted_at_ms,created_at_ms,updated_at_ms)
            SELECT printf('photo-%04d',i),CASE WHEN i%7=0 THEN 'p' ELSE 'f' END,'photo',i%21,i%11=0,CASE WHEN i%17=0 THEN 1 END,1,1 FROM seq;
            INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
            SELECT 'file'||id,id,folder_id,(CASE WHEN capture_at_ms%2=0 THEN '2025/Hawaii Trip/' ELSE 'Home/' END)||id||'.png',
              'primary','image/png','png',10,1,id,1,1 FROM assets;
            INSERT INTO user_overrides(asset_id,geo_city,capture_at_ms,updated_at_ms)
            SELECT id,'HAWAII',-5,1 FROM assets WHERE capture_at_ms=3;
            INSERT INTO deterministic_photo_meta(asset_id,camera_make,lens_model)
            SELECT id,'ExampleBrand','SUNDIAL' FROM assets WHERE capture_at_ms=9;")?;
        let scope = RbacScope::RestrictedFolders(vec!["f".into()]);
        for (q, where_sql) in [
            (
                SearchRequest {
                    geo_query: Some("hawaii trip".into()),
                    ..Default::default()
                },
                "(capture_at_ms%2=0 OR capture_at_ms=3)",
            ),
            (
                SearchRequest {
                    query: Some("hawaii".into()),
                    ..Default::default()
                },
                "(capture_at_ms%2=0 OR capture_at_ms=3)",
            ),
            (
                SearchRequest {
                    exclude_geo_query: Some("HaWaIi".into()),
                    ..Default::default()
                },
                "(capture_at_ms%2=1 AND capture_at_ms!=3)",
            ),
            (
                SearchRequest {
                    query: Some("sundial".into()),
                    ..Default::default()
                },
                "capture_at_ms=9",
            ),
            (
                SearchRequest {
                    query: Some("examplebrand".into()),
                    ..Default::default()
                },
                "capture_at_ms=9",
            ),
            (
                SearchRequest {
                    geo_query: Some("samples".into()),
                    ..Default::default()
                },
                "1",
            ),
            (
                SearchRequest {
                    query: Some("awa".into()),
                    ..Default::default()
                },
                "0",
            ),
        ] {
            for (sort, dir) in [("capture_asc", "ASC"), ("capture_desc", "DESC")] {
                let req = SearchRequest {
                    limit: Some(43),
                    sort_by: Some(sort.to_string()),
                    ..q.clone()
                };
                let mut stmt=db.prepare(&format!("SELECT id FROM assets WHERE is_hidden=0 AND deleted_at_ms IS NULL
                    AND folder_id='f' AND {where_sql} ORDER BY CASE WHEN capture_at_ms=3 THEN -5 ELSE capture_at_ms END {dir},id {dir}"))?;
                let expected = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut cursor = None;
                let mut got = vec![];
                loop {
                    let page = sql_search_page(&db, &scope, &req, cursor.as_ref())?;
                    assert_eq!(page.total, expected.len() as i64, "{req:?}");
                    got.extend(page.items.into_iter().map(|i| i.id));
                    assert!(got.len() <= expected.len());
                    cursor = page.after;
                    if cursor.is_none() {
                        break;
                    }
                }
                assert_eq!(got, expected, "{req:?}");
                if got.len() > 43 {
                    let next = SearchRequest {
                        offset: Some(43),
                        ..req
                    };
                    let paged = sql_search_page(&db, &scope, &next, None)?;
                    assert_eq!(paged.items[0].id, expected[43]);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn keyset_passes_the_old_limit_and_breaks_ties_on_all_sorts() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms) VALUES('f','A','/a',1,1);
        WITH RECURSIVE nums(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM nums WHERE x<5107)
        INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms,is_favorite)
        SELECT printf('id-%05d',x),'f','photo',x%89,1,1,x%2 FROM nums;
        INSERT INTO deterministic_photo_meta(asset_id,iso,aperture_f,shutter_speed_sec,focal_length_mm)
        SELECT id,capture_at_ms%4,2.8,0.015,55 FROM assets WHERE capture_at_ms%3!=0;")?;
        for mode in [
            "capture_desc",
            "capture_asc",
            "iso_desc",
            "best",
            "focal_asc",
            "duration_desc",
            "aperture_asc",
            "shutter_desc",
        ] {
            let mut seen = std::collections::HashSet::new();
            let mut cursor = None;
            let req = SearchRequest {
                sort_by: Some(mode.into()),
                limit: Some(499),
                ..Default::default()
            };
            loop {
                let page = sql_search_page(&db, &RbacScope::AdminAll, &req, cursor.as_ref())?;
                assert_eq!(page.total, 5107, "{mode}");
                for item in page.items {
                    assert!(seen.insert(item.id), "{mode}");
                }
                cursor = page.after;
                if cursor.is_none() {
                    break;
                }
            }
            assert_eq!(seen.len(), 5107, "{mode}");
        }
        Ok(())
    }

    #[test]
    fn peak_calendar_respects_media_dates_scope_and_ties() -> DbResult<()> {
        use CalendarPeriod::{Month, Year};
        use ChatMedia::{All, Photos, Videos};
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
           VALUES ('f','Family','/f',1,1),('p','Personal','/p',1,1);
           INSERT INTO assets(id,folder_id,kind,capture_at_ms,is_hidden,deleted_at_ms,created_at_ms,updated_at_ms)
           VALUES ('1','f','photo',-1,0,NULL,1,1),
                  ('2','f','live_photo',0,0,NULL,1,1),
                  ('3','f','video',unixepoch('2025-11-01')*1000,0,NULL,1,1),
                  ('4','f','video',unixepoch('2025-12-01')*1000,0,NULL,1,1),
                  ('5','f','photo',0,1,NULL,1,1),
                  ('6','f','photo',0,0,42,1,1),
                  ('7','p','photo',0,0,NULL,1,1),
                  ('8','f','photo',9223372036854775807,0,NULL,1,1);")?;
        let scope = RbacScope::RestrictedFolders(vec!["f".into()]);
        let peak = |label: &str, count, tied| {
            Some(PeakPeriod {
                label: label.into(),
                count,
                tied,
            })
        };
        assert_eq!(
            peak_chat_period(&db, &scope, Year, Photos, 0)?,
            peak("1970", 1, true)
        );
        assert_eq!(
            peak_chat_period(&db, &scope, Month, Photos, -60)?,
            peak("1969-12", 2, false)
        );
        assert_eq!(
            peak_chat_period(&db, &scope, Year, Videos, 0)?,
            peak("2025", 2, false)
        );
        assert_eq!(
            peak_chat_period(&db, &scope, Year, All, 60)?,
            peak("2025", 2, true)
        );
        assert_eq!(
            peak_chat_period(&db, &RbacScope::AdminAll, Year, Photos, 0)?,
            peak("1970", 2, false)
        );
        assert_eq!(
            peak_chat_period(&db, &RbacScope::RestrictedFolders(vec![]), Year, All, 0)?,
            None
        );
        Ok(())
    }

    #[test]
    fn chat_calendar_keeps_recent_years_and_busiest_months_scoped() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
          VALUES ('f','Family','/f',1,1),('p','Personal','/p',1,1);
          WITH RECURSIVE years(y) AS (VALUES(2010) UNION ALL SELECT y+1 FROM years WHERE y<2025)
          INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
          SELECT printf('a%d',y),'f','photo',unixepoch(printf('%d-01-02',y))*1000,1,1 FROM years;
          INSERT INTO assets(id,folder_id,kind,capture_at_ms,is_hidden,deleted_at_ms,created_at_ms,updated_at_ms)
          VALUES ('s','p','photo',unixepoch('2008-12-20')*1000,0,NULL,1,1),
                 ('h','f','photo',unixepoch('2007-12-20')*1000,1,NULL,1,1),
                 ('d','f','photo',unixepoch('2030-12-20')*1000,0,3,1,1),
                 ('u','f','photo',9223372036854775807,0,NULL,1,1),
                 ('b','f','photo',unixepoch('2024-01-12')*1000,0,NULL,1,1),
                 ('e','f','photo',unixepoch('2025-01-29')*1000,0,NULL,1,1),
                 ('c','f','photo',unixepoch('2010-01-03')*1000,0,NULL,1,1),
                 ('a','f','photo',unixepoch('2010-01-01')*1000,0,NULL,1,1);")?;
        let scoped =
            load_library_chat_summary(&db, &RbacScope::RestrictedFolders(vec!["f".into()]))?;
        assert_eq!(scoped.total_assets, 21);
        assert_eq!(
            scoped.date_range,
            Some(("2010-01-01".into(), "2025-01-29".into()))
        );
        let peak = peak_chat_period(
            &db,
            &RbacScope::RestrictedFolders(vec!["f".into()]),
            CalendarPeriod::Year,
            ChatMedia::Photos,
            0,
        )?
        .unwrap();
        assert_eq!(
            (peak.label.as_str(), peak.count, peak.tied),
            ("2010", 3, false)
        );
        assert_eq!(scoped.year_counts.len(), 12);
        assert_eq!(scoped.year_counts[0], ("2025".into(), 2));
        assert_eq!(scoped.year_counts[11], ("2014".into(), 1));
        assert_eq!(scoped.top_months.len(), 12);
        assert_eq!(
            &scoped.top_months[..3],
            &[
                ("2010-01".into(), 3),
                ("2025-01".into(), 2),
                ("2024-01".into(), 2)
            ]
        );
        let all = load_library_chat_summary(&db, &RbacScope::AdminAll)?;
        assert_eq!(all.date_range.unwrap().0, "2008-12-20");
        let none = load_library_chat_summary(&db, &RbacScope::RestrictedFolders(vec![]))?;
        assert_eq!(none.date_range, None);
        assert!(none.year_counts.is_empty() && none.top_months.is_empty());
        Ok(())
    }

    #[test]
    fn collection_labels_preserve_nested_and_windows_paths() {
        for (path, label) in [
            ("photo.jpg", "Root"),
            ("a/b.jpg", "a"),
            (r"2025\山と海\file.raw", "山と海"),
            (r"Album/Trip\lake\x.heic", "Trip"),
            ("album//x.jpg", "album"),
            ("/outside.jpg", "Root"),
            ("Year/Events/", "Events"),
        ] {
            assert_eq!(chat_collection(path, "Root"), label, "{path}");
        }
    }

    #[test]
    fn ignored_assignments_never_count_for_people_or_search() -> DbResult<()> {
        use crate::repo::people;
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        // An older or restored record may retain its assignment after dismissal.
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
             VALUES('f','Camera','/f',1,1);
             INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
             VALUES('a','f','photo',1,1,1),('b','f','photo',2,1,1);
             INSERT INTO people(id,name,created_at_ms,updated_at_ms)
             VALUES('x','Alex',1,1),('y','Samira',1,1);
             INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,ignored,created_at_ms,updated_at_ms)
             VALUES('kept','a','x',0,0,0.2,0.2,0.9,0,1,1),
                   ('wrong','b','x',0,0,0.2,0.2,0.9,1,1,1),
                   ('dismissed','b','y',0.5,0.5,0.2,0.2,0.9,1,1,1);"
        )?;
        for scope in [
            RbacScope::AdminAll,
            RbacScope::RestrictedFolders(vec!["f".into()]),
        ] {
            assert_eq!(chat_person_counts(&db, &scope)?, vec![("Alex".into(), 1)]);
            assert_eq!(people::named_people(&db, &scope)?.len(), 1);
            assert_eq!(people::list_people(&db, &scope)?.len(), 1);
            assert!(people::get_person_by_id(&db, &scope, "y")?.is_none());
            assert_eq!(people::list_person_assets(&db, &scope, "x", None, 20)?.2, 1);
            let include = SearchRequest {
                person_ids: Some(vec!["x".into()]),
                ..Default::default()
            };
            let exclude = SearchRequest {
                exclude_person_ids: Some(vec!["x".into()]),
                ..Default::default()
            };
            for (request, id) in [(&include, "a"), (&exclude, "b")] {
                let page = sql_search_page(&db, &scope, request, None)?;
                assert_eq!(page.total, 1);
                assert_eq!(page.items[0].id, id);
            }
            let any = SearchRequest::default();
            assert!(search_metadata_matches(&db, &scope, &any, "Samira", 20)?.is_empty());
            assert_eq!(
                search_metadata_matches(&db, &scope, &any, "Alex", 20)?,
                vec!["a"]
            );
        }
        Ok(())
    }

    #[test]
    fn direct_overviews_expand_without_losing_scope_or_counting_pairs_twice() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch(r"INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
            VALUES('f','  Camera  ','/f',1,1),('p','Private','/p',1,1);
            INSERT INTO assets(id,folder_id,kind,capture_at_ms,is_hidden,deleted_at_ms,created_at_ms,updated_at_ms)
            VALUES('a','f','photo',1,0,NULL,1,1),('b','f','photo',1,0,NULL,1,1),('c','f','photo',2,0,NULL,1,1),
                  ('t','f','photo',2,0,2,1,1),('h','f','photo',2,1,NULL,1,1),('p','p','photo',2,0,NULL,1,1);
            INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
            SELECT id,id,folder_id,CASE id WHEN 'a' THEN '2025/Beach/a.jpg' WHEN 'b' THEN 'Beach\b.jpg' WHEN 'c' THEN 'c.jpg' ELSE 'Other/'||id||'.jpg' END,
            'primary','image/jpeg','jpg',10,1,id,1,1 FROM assets;
            INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
            VALUES('motion','a','f','2025\Beach\a.mov','live_video','video/quicktime','mov',12,1,'motion',1,1),
                  ('raw','b','f','Camera/b.raw','raw','image/raw','raw',23,1,'raw',1,1);
            INSERT INTO user_overrides(asset_id,geo_city,updated_at_ms)
            SELECT id,CASE id WHEN 'b' THEN 'Honolulu' WHEN 'c' THEN NULL WHEN 'a' THEN 'Honolulu' ELSE 'Elsewhere' END,1 FROM assets;
            INSERT INTO people(id,name,is_hidden,created_at_ms,updated_at_ms) VALUES('x','Alex',0,1,1),('y','Hidden',1,1,1);
            INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,created_at_ms,updated_at_ms)
            SELECT id,id,CASE WHEN id='c' THEN 'y' ELSE 'x' END,0,0,0.25,0.25,0.99,1,1 FROM assets;
            INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,created_at_ms,updated_at_ms)
            VALUES('extra','a','x',0.5,0.5,0.25,0.25,0.99,1,1);")?;
        let scope = RbacScope::RestrictedFolders(vec!["f".into()]);
        let people = load_chat_details(&db, &scope, ChatDetail::People, None)?;
        assert_eq!(people.total_assets, 3);
        assert_eq!(people.person_counts, vec![("Alex".into(), 2)]);
        assert!(people.folders.is_empty());
        assert!(people.top_places.is_empty() && people.date_range.is_none());
        let trips = load_chat_details(
            &db,
            &scope,
            ChatDetail::Collections,
            Some((ChatDetail::People, people)),
        )?;
        assert_eq!(
            trips.folders,
            vec![("Beach".into(), 2), ("Camera".into(), 2)]
        );
        assert_eq!(trips.top_places, vec![("Honolulu".into(), 2)]);
        assert!(trips.date_range.is_none());
        let expected = load_library_chat_summary(&db, &scope)?;
        let full = load_chat_details(
            &db,
            &scope,
            ChatDetail::Full,
            Some((ChatDetail::Collections, trips)),
        )?;
        assert_eq!(full, expected);
        assert_eq!(full.year_counts, vec![("1970".into(), 3)]);
        let again = load_chat_details(
            &db,
            &scope,
            ChatDetail::People,
            Some((ChatDetail::Full, full)),
        )?;
        assert_eq!(again, expected);
        let all = load_library_chat_summary(&db, &RbacScope::AdminAll)?;
        assert_eq!(all.person_counts, vec![("Alex".into(), 3)]);
        assert_eq!(all.folders.last(), Some(&("Other".into(), 1)));
        Ok(())
    }

    #[test]
    fn most_common_collections_keep_alphabetic_ties_at_the_limit() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
            VALUES('f','Camera','/f',1,1);
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<102)
            INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
            SELECT printf('%03d',i),'f','photo',i,1,1 FROM n;
            INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
            SELECT id,id,'f',(CASE WHEN id>'099' THEN 'Zoo' ELSE id END)||'/'||id||'.jpg',
              'primary','image/jpeg','jpg',10,1,id,1,1 FROM assets;")?;
        let names = chat_collections(&db, &RbacScope::AdminAll)?;
        assert_eq!(names.len(), 20);
        assert_eq!(names[0], ("Zoo".into(), 3));
        for (i, (label, n)) in names.iter().enumerate().skip(1) {
            assert_eq!(label, &format!("{i:03}"));
            assert_eq!(*n, 1);
        }
        Ok(())
    }

    #[test]
    fn chat_facets_match_the_visible_library_across_edits() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
          VALUES ('f','Family','/f',1,1),('p','Personal','/p',1,1);
          INSERT INTO assets(id,folder_id,kind,is_favorite,capture_at_ms,created_at_ms,updated_at_ms)
          VALUES('a','f','photo',0,1,1,1),('b','p','photo',1,2,2,2),('c','p','video',0,3,3,3);")?;
        for sql in ["SELECT 1",
            "INSERT INTO deterministic_photo_meta(asset_id,camera_model,lens_model) VALUES('b','Sony','90mm'),('a','Canon',' Kit ')",
            "UPDATE deterministic_photo_meta SET camera_model='Sony' WHERE asset_id='a'",
            "UPDATE assets SET folder_id='p',is_favorite=1 WHERE id='a'",
            "UPDATE assets SET is_hidden=1 WHERE id='a'",
            "UPDATE assets SET deleted_at_ms=42 WHERE id='b'",
            "UPDATE assets SET is_hidden=0,deleted_at_ms=NULL",
            "DELETE FROM deterministic_photo_meta WHERE asset_id='a'",
            "DELETE FROM assets WHERE id='b'",
            "DELETE FROM folders WHERE id='p'"]{
            db.execute_batch(sql)?;
            for scope in [RbacScope::AdminAll,RbacScope::RestrictedFolders(vec!["f".into()]),RbacScope::RestrictedFolders(vec![])]{
                let quick=quick_chat_summary(&db,&scope)?;
                let full=load_library_chat_summary(&db,&scope)?;
                // Keep an independent check on the triggers even though both
                // the detailed and fast summaries now read the same facets.
                let mut args = vec![];
                let allowed = rbac_sql::folder_clause("a",&scope,&mut args);
                let mut stmt=db.prepare(&format!("SELECT a.kind,COUNT(*),SUM(a.is_favorite) FROM assets a
                    WHERE a.is_hidden=0 AND a.deleted_at_ms IS NULL AND {allowed} GROUP BY a.kind ORDER BY COUNT(*) DESC,a.kind"))?;
                let raw=stmt.query_map(params_from_iter(args),|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?)))?
                    .collect::<Result<Vec<_>,_>>()?;
                assert_eq!(quick.total_assets,raw.iter().map(|row|row.1).sum::<i64>(),"{sql}");
                assert_eq!(quick.favorite_count,raw.iter().map(|row|row.2).sum::<i64>(),"{sql}");
                assert_eq!(quick.kind_counts,raw.into_iter().map(|(k,n,_)|(k,n)).collect::<Vec<_>>(),"{sql}");
                assert_eq!((quick.total_assets,quick.favorite_count),(full.total_assets,full.favorite_count),"{sql}");
                let names=|v:&[(String,i64)]|v.iter().map(|(s,_)|s.clone()).collect::<Vec<_>>();
                assert_eq!((names(&quick.camera_counts),names(&quick.lens_counts)),list_distinct_gear(&db,&scope)?,"{sql}");
                assert_eq!(quick.kind_counts,full.kind_counts,"{sql}");
            }
        }
        Ok(())
    }
}
