mod explicit;
mod people;

pub(super) use explicit::ground_filters;

use crate::chat::schema::{merge_router_plan, shift_plan_dates_to_utc};
use crate::chat::sidecar::{
    has_word, is_meta_library_question, plan_has_any_criteria, season_date_range_ms,
    strip_folder_count, strip_semantic_filler, try_apply_filter_removal,
};
use crate::chat::{ChatRouterBackend, ChatTurnInput, RerankCandidate, RerankResult};
use crate::AiError;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, TimeZone, Utc};
pub(super) use people::ground_people;
use std::time::Duration;
use truongphoto_core::{AssetKind, ChatTier, RouterPlan};

/// Tier 0 deterministic offline natural-language query router.
///
/// Parses dates, media kinds, favorites, RBAC-visible person names, negations/exclusions,
/// face counts, EXIF parameters (focal length, aperture, ISO, shutter), orientation,
/// superlative sorts, locations/folders, cameras, lenses, tags, OCR phrases, and semantic
/// keywords without requiring any LLM weights.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClassicChatRouter;

impl ClassicChatRouter {
    pub fn new() -> Self {
        Self
    }

    pub fn parse_turn(&self, input: &ChatTurnInput) -> RouterPlan {
        let mut text = input.user_message.trim().to_string();
        let mut turn = RouterPlan::default();

        if text.is_empty() {
            let mut merged = merge_router_plan(&input.prior_filters, &turn);
            merged.assistant_reply =
                "Tell me what photos or videos you are looking for.".to_string();
            merged.follow_up_suggestions = build_suggestions(&merged);
            return merged;
        }

        if let Some(plan) = filter_control(&text, &input.prior_filters) {
            return plan;
        }

        // Treat sign text as data, even if it contains a name, date, or
        // command such as “clear filters”. Parse the remainder normally.
        let (ocr_terms, after_ocr) = extract_ocr(&text);
        turn.ocr_terms = ocr_terms;
        text = after_ocr;

        // 0. Deterministic single-filter removal ("remove the location filter", clickable chip removal).
        let lower_raw = text.to_ascii_lowercase();
        if try_apply_filter_removal(&lower_raw, &input.prior_filters, &mut turn) {
            let mut merged = merge_router_plan(&input.prior_filters, &turn);
            merged.assistant_reply = build_assistant_reply(&merged);
            merged.follow_up_suggestions = build_suggestions(&merged);
            return merged;
        }

        // 0b. Informational meta-questions ("who are in my pics", "what cameras do I use", "hi", etc.)
        // Keep filtered count queries ("how many photos of Sebastian", "how many videos") as searches,
        // while keeping "how many photos in my library?" / "in total" as library-meta answers!
        let lower_no_library_in = lower_raw
            .replace("in my library", "")
            .replace("in the library", "")
            .replace("in my collection", "")
            .replace("in my photo library", "")
            .replace("in total", "");
        let has_specific_count_filter = (lower_raw.contains("how many")
            || lower_raw.contains("total "))
            && (lower_no_library_in.contains(" of ")
                || lower_no_library_in.contains(" in ")
                || lower_no_library_in.contains(" from ")
                || lower_no_library_in.contains(" with ")
                || lower_raw.contains("how many video")
                || lower_raw.contains("how many favorite")
                || lower_raw.contains("how many favourite")
                || input
                    .known_person_names
                    .iter()
                    .any(|p| find_word_phrase_ci(&lower_raw, p).is_some()));

        if is_meta_library_question(&lower_raw) && !has_specific_count_filter {
            return RouterPlan {
                intent: Some("answer".to_string()),
                clear_prior_filters: true,
                ..Default::default()
            };
        }

        // 1. Clear / reset triggers & implicit new-topic detection.
        let (explicit_cleared, after_clear) = extract_clear_trigger(&text);
        let mut cleared = explicit_cleared;
        text = after_clear;

        // Implicit topic switch: "show me ...", "find ...", "search ..." starts a fresh search
        // unless the user used a refinement cue ("only", "also", "narrow", "just", "from those", etc.).
        if !cleared && plan_has_any_criteria(&input.prior_filters) {
            let starts_fresh = [
                "show me ",
                "show my ",
                "show all ",
                "find ",
                "search ",
                "get me ",
                "give me ",
                "pull up ",
                "what did i shoot",
                "what have i shot",
            ]
            .iter()
            .any(|p| lower_raw.starts_with(p));
            let is_refinement = [
                "only ",
                "just ",
                "also ",
                "narrow",
                "from those",
                "in those",
                "of those",
                "from these",
                "of these",
                "among ",
                "within ",
                "without ",
                "except ",
                "but ",
            ]
            .iter()
            .any(|p| lower_raw.contains(p));
            if starts_fresh && !is_refinement {
                cleared = true;
            }
        }
        turn.clear_prior_filters = cleared;

        // 1b. Entity swap ("what about AJ?", "how about Sebastian?") replaces prior person_names
        // while keeping other active filters.
        let is_entity_swap = lower_raw.starts_with("what about ")
            || lower_raw.starts_with("how about ")
            || lower_raw.starts_with("now show ")
            || lower_raw.starts_with("switch to ");

        // 3. Relative and absolute dates (must run BEFORE location extraction so `in 2024`
        // or `in March 2025` is consumed as a date rather than a location, while skipping tokens
        // that match known people like "April"/"May"/"June" or known folder names like "Japan 2024").
        let (date_range, after_dates) = extract_date_range(
            &text,
            input.current_date_utc,
            &input.known_person_names,
            &input.library.known_folders,
        );
        if let Some((from_ms, to_ms)) = date_range {
            turn.date_from_ms = from_ms;
            turn.date_to_ms = to_ms;
            shift_plan_dates_to_utc(&mut turn, input.tz_offset_minutes);
        }
        text = after_dates;

        // Match full names before aliases and consume person exclusions
        // before the location parser can interpret them as places.
        let people = people::extract(&text, &input.known_person_names, None);
        turn.match_any_person = people.any;
        turn.person_names = people.included;
        turn.exclude_person_names = people.excluded;
        text = people.rest;

        let (excl_loc, after_el) = extract_excluded_location(&text, &input.library.known_folders);
        turn.exclude_location_query = excl_loc;
        text = after_el;

        for phrase in [
            "no videos",
            "no video",
            "not videos",
            "not video",
            "without videos",
            "without video",
            "excluding videos",
        ] {
            let (found, next) = strip_phrase_ci(&text, phrase);
            if found {
                turn.exclude_kind = Some(AssetKind::Video);
                text = next;
                break;
            }
        }

        for neg_phrase in [
            "without any people",
            "without people",
            "no people",
            "without faces",
            "no faces",
            "unpeopled",
            "nobody",
        ] {
            if neg_phrase == "nobody" && has_word(&text.to_ascii_lowercase(), "nobody else") {
                continue;
            }
            let (found, next) = strip_phrase_ci(&text, neg_phrase);
            if found {
                turn.has_people = Some(false);
                text = next;
            }
        }

        // 5. Face-count cues ("solo", "couple", "group shot").
        let (min_f, max_f, after_fc) = extract_face_counts(&text, !turn.person_names.is_empty());
        turn.min_faces = min_f;
        turn.max_faces = max_f;
        text = after_fc;

        // 6. Known library lenses & known cameras FIRST so focal/aperture tokens inside lens/camera
        // names (e.g., "FE 24-70mm F2.8 GM II") are matched intact before numeric EXIF extraction runs!
        text = extract_equipment(&text, input, &mut turn);
        if turn.camera_model.is_none() {
            let (fallback_cam, after_cam) = extract_camera_fallback(&text);
            turn.camera_model = fallback_cam;
            text = after_cam;
        }

        // 8. Orientation & superlative sort cues.
        let (orient, after_orient) = extract_orientation(&text);
        turn.orientation = orient;
        text = after_orient;

        let (sort_by, after_sort) = extract_sort_by(&text);
        turn.sort_by = sort_by;
        text = after_sort;

        // 9. Tags (`tagged ...`, `tag ...`, `#hashtag`).
        let (tags, after_tags) = extract_tags(&text);
        turn.tags = tags;
        text = after_tags;

        // 10. Media kinds (`only videos`, `live photos`, `motion photos`, `raw`, `photos`).
        let (kind, after_kind) = extract_kind(&text);
        turn.kind = kind;
        text = after_kind;

        // 11. Favorites (`favorites`, `favourites`, `starred`).
        let (fav, after_fav) = extract_favorite(&text);
        turn.favorite = fav;
        text = after_fav;

        // 12. Known library folders & locations (`in <Place>`, `from <Place>`, `at <Place>`).
        let (location, after_loc) = extract_location(&text, &input.library.known_folders);
        turn.location_query = location;
        text = after_loc;

        // 13. Broad people presence ("show me people" / "my friends") when no specific person named.
        if turn.has_people.is_none() && turn.person_names.is_empty() {
            for kw in ["my friends", "friends", "people", "everyone", "folks"] {
                let (found, next) = strip_phrase_ci(&text, kw);
                if found {
                    turn.has_people = Some(true);
                    text = next;
                    break;
                }
            }
        }

        // 14. Remaining meaningful content terms become `semantic_query` (cleaned with shared filler stripper).
        let raw_semantic = extract_semantic_query(&text);
        turn.semantic_query = raw_semantic.and_then(|s| {
            let cleaned = strip_semantic_filler(&s)?;
            let low = cleaned.to_ascii_lowercase();
            if turn.orientation.is_some()
                && matches!(
                    low.as_str(),
                    "wallpaper"
                        | "wallpapers"
                        | "phone wallpaper"
                        | "desktop wallpaper"
                        | "background"
                        | "lock screen"
                )
            {
                None
            } else if matches!(low.as_str(), "outdoor" | "outdoors") {
                Some("outdoor nature landscape".to_string())
            } else if matches!(low.as_str(), "indoor" | "indoors") {
                Some("indoor room interior".to_string())
            } else {
                Some(cleaned)
            }
        });

        // Apply entity swap if requested ("what about AJ?").
        let base_prior = if is_entity_swap && !turn.person_names.is_empty() {
            let mut p = input.prior_filters.clone();
            p.person_names.clear();
            p
        } else {
            input.prior_filters.clone()
        };

        // 15. Vague/exploratory browsing rescue when no explicit filter or semantic term survived.
        // Check `!explicit_cleared` (NOT `!turn.clear_prior_filters`) so implicit topic switches like
        // `"show me cool pics"` or `"show me my best photos"` after any prior turn still work!
        let mut merged = merge_router_plan(&base_prior, &turn);
        if !plan_has_any_criteria(&merged) && !explicit_cleared {
            let wants_recent = [
                "recent",
                "latest",
                "newest",
                "what did i shoot",
                "what have i shot",
                "everything",
                "all my",
                "my photos",
                "my pics",
                "browse",
            ]
            .iter()
            .any(|kw| lower_raw.contains(kw));
            let wants_best = [
                "cool",
                "best",
                "favorite",
                "favourite",
                "highlight",
                "standout",
                "surprise",
                "interesting",
                "awesome",
                "amazing",
                "great",
                "nice",
                "good",
                "random",
                "throwback",
                "memories",
            ]
            .iter()
            .any(|kw| has_word(&lower_raw, kw) || lower_raw.contains(kw));

            if wants_recent {
                merged.sort_by = Some("capture_desc".to_string());
                merged.clear_prior_filters = true;
            } else if wants_best {
                merged.sort_by = Some("best".to_string());
                merged.clear_prior_filters = true;
            }
        }

        merged.assistant_reply = build_assistant_reply(&merged);
        merged.follow_up_suggestions = build_suggestions(&merged);
        merged
    }
}

impl ChatRouterBackend for ClassicChatRouter {
    fn route_turn(&self, _tier: ChatTier, input: &ChatTurnInput) -> Result<RouterPlan, AiError> {
        Ok(self.parse_turn(input))
    }

    fn rerank_thumbnails(
        &self,
        _tier: ChatTier,
        _user_message: &str,
        _candidates: &[RerankCandidate],
    ) -> Result<Option<RerankResult>, AiError> {
        Ok(None)
    }

    fn evict_idle(&self, _max_idle: Duration) -> usize {
        0
    }

    fn is_loaded(&self) -> bool {
        false
    }
}

/// Handle the controls emitted by ChatView without inference. Match the
/// label independently of its value: a tag can itself contain a command or
/// a word like "filter", and a place and a person can have the same name.
pub fn filter_control(message: &str, prior: &RouterPlan) -> Option<RouterPlan> {
    let lower = message.trim().to_lowercase();
    let mut next = if matches!(
        lower.as_str(),
        "clear filters" | "reset filters" | "start over"
    ) {
        RouterPlan::default()
    } else {
        let chip = lower.strip_prefix("remove the ")?.strip_suffix(" filter")?;
        let mut next = prior.clone();
        match chip.split_once(':') {
            Some((field, value)) => {
                let value = value.trim();
                let keep = |s: &String| s.trim().to_lowercase() != value;
                match field {
                    "search" => next.semantic_query = None,
                    "kind" => next.kind = None,
                    "exclude" => next.exclude_kind = None,
                    "location" => next.location_query = None,
                    "not in" => next.exclude_location_query = None,
                    "person" | "or person" => {
                        next.person_names.retain(keep);
                        next.match_any_person &= next.person_names.len() > 1;
                    }
                    "without" => next.exclude_person_names.retain(keep),
                    "people" => next.has_people = None,
                    "faces" => (next.min_faces, next.max_faces) = (None, None),
                    "tag" => next.tags.retain(keep),
                    "ocr" => next.ocr_terms = None,
                    "camera" => next.camera_model = None,
                    "lens" => next.lens_model = None,
                    "orientation" => next.orientation = None,
                    "focal" => (next.focal_length_min_mm, next.focal_length_max_mm) = (None, None),
                    "aperture" => (next.aperture_min_f, next.aperture_max_f) = (None, None),
                    "shutter" => {
                        (next.shutter_speed_min_sec, next.shutter_speed_max_sec) = (None, None)
                    }
                    "iso" => (next.iso_min, next.iso_max) = (None, None),
                    "sort" => next.sort_by = None,
                    "date" => (next.date_from_ms, next.date_to_ms) = (None, None),
                    _ => return None,
                }
            }
            None if matches!(chip, "favorites" | "exclude favorites") => next.favorite = None,
            None if chip.starts_with("from ") || chip.starts_with("until ") || chip == "date" => {
                (next.date_from_ms, next.date_to_ms) = (None, None);
            }
            _ => return None,
        }
        next
    };
    next.intent = Some("search".to_string());
    next.clear_prior_filters = true;
    next.person_choices.retain(|key, _| {
        next.person_names
            .iter()
            .chain(&next.exclude_person_names)
            .any(|name| name.trim().to_lowercase() == *key)
    });
    next.assistant_reply = build_assistant_reply(&next);
    next.follow_up_suggestions = build_suggestions(&next);
    Some(next)
}

/// Recognize only short, self-contained filter commands. Words left over
/// after extracting the filters must be request boilerplate. In particular,
/// keep the selected model for free text, uncued names and open questions.
pub fn is_filter_only_request(input: &ChatTurnInput) -> bool {
    let text = input.user_message.trim().trim_end_matches(['.', '!', '?']);
    if text.is_empty() || text.len() > 120 {
        return false;
    }
    // Only the literal OCR part is removed. "Signs with the text ..."
    // still has a visual subject and may benefit from the model.
    let (ocr, rest) = extract_ocr(text);
    let lower = rest.to_ascii_lowercase();
    let (dates, rest) = if explicit::has_calendar_date(&lower)
        || ["last ", "past ", "this ", "today", "yesterday"]
            .iter()
            .any(|w| lower.contains(w))
    {
        extract_date_range(
            &lower,
            input.current_date_utc,
            &input.known_person_names,
            &input.library.known_folders,
        )
    } else {
        (None, lower)
    };
    let has_person_cue = rest.split_whitespace().any(|word| {
        matches!(
            word,
            "featuring" | "of" | "with" | "without" | "except" | "excluding" | "not" | "no"
        )
    });
    let (has_person, rest) = if has_person_cue && !input.known_person_names.is_empty() {
        let people = people::extract(&rest, &input.known_person_names, None);
        if !people.all_explicit || people.rest.split_whitespace().any(|w| w == "or") {
            return false;
        }
        (
            !people.included.is_empty() || !people.excluded.is_empty(),
            people.rest,
        )
    } else {
        (false, rest)
    };
    let (has_count, rest) = if let Some((_, _, rest)) = numbered_faces(&rest) {
        (true, rest)
    } else {
        (false, rest)
    };
    let (has_gear, rest) = if rest.bytes().any(|b| b.is_ascii_digit()) {
        let mut filters = RouterPlan::default();
        let remaining = extract_equipment(&rest, input, &mut filters);
        if (filters.shutter_speed_min_sec.is_some() || filters.shutter_speed_max_sec.is_some())
            && (has_word(&rest, "videos") || has_word(&rest, "video"))
        {
            return false;
        }
        (plan_has_any_criteria(&filters), remaining)
    } else {
        (false, rest)
    };
    let (orientation, rest) = extract_orientation(&rest);
    let (sort, rest) = extract_sort_by(&rest);
    if !matches!(sort.as_deref(), None | Some("capture_desc" | "capture_asc")) {
        return false;
    }
    let (kind, rest) = extract_kind(&rest);
    let (favorite, rest) = extract_favorite(&rest);
    let (has_place, rest) = direct_place(rest, text, &input.library.known_folders);
    if ocr.is_none()
        && !has_person
        && !has_count
        && !has_place
        && !has_gear
        && orientation.is_none()
        && dates.is_none()
        && sort.is_none()
        && kind.is_none()
        && favorite.is_none()
    {
        return false;
    }
    rest.split_whitespace().all(|word| {
        (has_count && matches!(word, "with" | "featuring" | "containing"))
            || (has_gear && matches!(word, "and" | "at" | "with" | "a" | "an"))
            || matches!(
                word,
                "please"
                    | "show"
                    | "find"
                    | "search"
                    | "for"
                    | "get"
                    | "give"
                    | "me"
                    | "my"
                    | "the"
                    | "all"
                    | "only"
                    | "just"
                    | "from"
                    | "in"
                    | "on"
                    | "during"
                    | "over"
                    | "these"
                    | "those"
                    | "ones"
                    | "taken"
                    | "shot"
                    | "shots"
            )
    })
}

/// A location shortcut needs an explicit place clause and the real spelling
/// in the request. Keep ordinary scene descriptions on the model path.
fn direct_place(rest: String, original: &str, folders: &[String]) -> (bool, String) {
    if !rest
        .split_whitespace()
        .any(|w| matches!(w, "in" | "from" | "at"))
    {
        return (false, rest);
    }
    let (Some(place), remaining) = extract_location(&rest, folders) else {
        return (false, rest);
    };
    let Some((start, end)) = find_word_phrase_ci(original, &place) else {
        return (false, rest);
    };
    let prep = without_article(original[..start].trim_end());
    if !["in", "from", "at"]
        .iter()
        .any(|p| prep.strip_suffix_ci_word(p).is_some())
    {
        return (false, rest);
    }
    let named = original[start..end].split_whitespace().all(|part| {
        part.chars().next().is_some_and(char::is_uppercase) && part.chars().any(char::is_lowercase)
    });
    if !named
        && !folders
            .iter()
            .any(|f| strip_folder_count(f).eq_ignore_ascii_case(&place))
    {
        return (false, rest);
    }
    (true, remaining)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '-'
}

fn find_word_phrase_ci(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    let lower_hay = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    if lower_needle.is_empty() {
        return None;
    }
    let mut search_from = 0usize;
    while let Some(rel_idx) = lower_hay[search_from..].find(&lower_needle) {
        let start = search_from + rel_idx;
        let end = start + lower_needle.len();
        let left_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let right_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if left_ok && right_ok {
            return Some((start, end));
        }
        let step = lower_hay[start..]
            .chars()
            .next()
            .map(|c| c.len_utf8())
            .unwrap_or(1);
        search_from = start + step;
    }
    None
}

fn remove_span(text: &str, start: usize, end: usize) -> String {
    let mut out = String::with_capacity(text.len());
    out.push_str(text[..start].trim_end());
    let rest = text[end..].trim_start();
    if !out.is_empty() && !rest.is_empty() {
        out.push(' ');
    }
    out.push_str(rest);
    out
}

fn strip_phrase_ci(text: &str, phrase: &str) -> (bool, String) {
    if let Some((s, e)) = find_word_phrase_ci(text, phrase) {
        (true, remove_span(text, s, e))
    } else {
        (false, text.to_string())
    }
}

fn extract_clear_trigger(text: &str) -> (bool, String) {
    let mut current = text.to_string();
    let mut cleared = false;

    for phrase in [
        "start over",
        "reset filters",
        "clear filters",
        "new search",
        "clear all",
        "reset search",
        "reset everything",
        "nevermind",
        "never mind",
        "forget that",
        "scratch that",
        "instead",
    ] {
        let (found, next) = strip_phrase_ci(&current, phrase);
        if found {
            cleared = true;
            current = next;
        }
    }

    let trimmed = current.trim().to_ascii_lowercase();
    if trimmed == "reset" || trimmed == "clear" {
        cleared = true;
        current.clear();
    }

    (cleared, current)
}

fn extract_ocr(text: &str) -> (Option<String>, String) {
    let current = text.to_string();

    for trigger in [
        "with the exact words",
        "with the exact text",
        "with exact words",
        "with the text",
        "text saying",
        "containing text",
        "with text",
        "saying",
    ] {
        if let Some((start, end)) = find_word_phrase_ci(&current, trigger) {
            let after = current[end..].trim_start();
            if let Some(first_ch) = after.chars().next() {
                let close = match first_ch {
                    '"' | '\'' => Some(first_ch),
                    '“' => Some('”'),
                    '‘' => Some('’'),
                    _ => None,
                };
                if let Some(quote) = close {
                    let inner_start = current.len() - after.len() + first_ch.len_utf8();
                    if let Some(rel_close) = current[inner_start..].find(quote) {
                        let phrase = current[inner_start..inner_start + rel_close]
                            .trim()
                            .to_string();
                        let span_end = inner_start + rel_close + quote.len_utf8();
                        let updated = remove_span(&current, start, span_end);
                        if !phrase.is_empty() {
                            return (Some(phrase), updated);
                        }
                    }
                }
            }

            let after_offset = current.len() - after.len();
            let (clause, consumed_len) = take_clause_tokens(after, 6, OCR_STOP_BOUNDARIES);
            if !clause.is_empty() {
                let updated = remove_span(&current, start, after_offset + consumed_len);
                return (Some(clause), updated);
            }
        }
    }

    // Bare "receipts" / "invoices" / "documents" flow through as Hybrid semantic+OCR queries
    // rather than strict OCR-only (most receipts don't literally print the word "receipt").
    (None, current)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

fn shift_month(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let total = year * 12 + (month as i32 - 1) + delta;
    let ny = total.div_euclid(12);
    let nm = (total.rem_euclid(12) + 1) as u32;
    (ny, nm)
}

fn date_range_ms(start: NaiveDate, end: NaiveDate) -> (i64, i64) {
    let start_dt = Utc.from_utc_datetime(&start.and_hms_opt(0, 0, 0).expect("valid 00:00:00"));
    let end_dt = Utc.from_utc_datetime(
        &end.and_hms_milli_opt(23, 59, 59, 999)
            .expect("valid 23:59:59.999"),
    );
    (start_dt.timestamp_millis(), end_dt.timestamp_millis())
}

fn parse_month_name(token: &str) -> Option<u32> {
    match token.to_ascii_lowercase().as_str() {
        "january" | "jan" => Some(1),
        "february" | "feb" => Some(2),
        "march" | "mar" => Some(3),
        "april" | "apr" => Some(4),
        "may" => Some(5),
        "june" | "jun" => Some(6),
        "july" | "jul" => Some(7),
        "august" | "aug" => Some(8),
        "september" | "sept" | "sep" => Some(9),
        "october" | "oct" => Some(10),
        "november" | "nov" => Some(11),
        "december" | "dec" => Some(12),
        _ => None,
    }
}

fn without_article(prefix: &str) -> &str {
    ["the", "my", "our"]
        .iter()
        .find_map(|w| prefix.strip_suffix_ci_word(w))
        .unwrap_or(prefix)
        .trim_end()
}

fn strip_optional_leading_prep(text: &str, match_start: usize) -> usize {
    let prefix = without_article(text[..match_start].trim_end());
    for prep in ["during", "from", "in", "on", "of", "since", "past", "over"] {
        if let Some(stripped) = prefix.strip_suffix_ci_word(prep) {
            return stripped.len();
        }
    }
    match_start
}

trait StripSuffixWord {
    fn strip_suffix_ci_word(&self, word: &str) -> Option<&str>;
}

impl StripSuffixWord for str {
    fn strip_suffix_ci_word(&self, word: &str) -> Option<&str> {
        if self.len() < word.len() {
            return None;
        }
        let split = self.len() - word.len();
        if !self.is_char_boundary(split) {
            return None;
        }
        if self[split..].eq_ignore_ascii_case(word)
            && self[..split]
                .chars()
                .next_back()
                .is_none_or(|c| !is_word_char(c))
        {
            Some(&self[..split])
        } else {
            None
        }
    }
}

type DateRangeBuilder = fn(NaiveDate, i32, u32) -> (NaiveDate, NaiveDate);
type DateBounds = (Option<i64>, Option<i64>);

fn closed_date_range_ms(start: NaiveDate, end: NaiveDate) -> DateBounds {
    let (s, e) = date_range_ms(start, end);
    (Some(s), Some(e))
}

fn small_quantity(word: &str) -> Option<i64> {
    const WORDS: [&str; 12] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        "twelve",
    ];
    word.parse::<i64>().ok().or_else(|| {
        WORDS
            .iter()
            .position(|s| word.eq_ignore_ascii_case(s))
            .map(|index| index as i64 + 1)
    })
}

fn recent_period(
    tokens: &[(&str, usize, usize)],
    today: NaiveDate,
) -> Option<(NaiveDate, usize, usize)> {
    tokens.windows(3).find_map(|win| {
        let (prefix, start, _) = win[0];
        if !prefix.eq_ignore_ascii_case("last") && !prefix.eq_ignore_ascii_case("past") {
            return None;
        }
        let n = small_quantity(win[1].0).filter(|n| (1..=3650).contains(n))?;
        let (unit, _, end) = win[2];
        let days = match unit.to_ascii_lowercase().as_str() {
            "day" | "days" => n,
            "week" | "weeks" => n * 7,
            "month" | "months" => n * 30,
            "year" | "years" => n * 365,
            _ => return None,
        };
        Some((
            today.checked_sub_signed(ChronoDuration::days(days))?,
            start,
            end,
        ))
    })
}

/// Keep relative day ranges consistent when a local model misses the dates
/// or interprets the time expression as a location or a visual description.
pub(super) fn recent_date_range(text: &str, today: NaiveDate) -> Option<((i64, i64), &str)> {
    let (from, start, end) = recent_period(&tokenize_with_spans(text), today)?;
    Some((date_range_ms(from, today), &text[start..end]))
}

fn extract_date_range(
    text: &str,
    now_utc: DateTime<Utc>,
    known_people: &[String],
    known_folders: &[String],
) -> (Option<DateBounds>, String) {
    let today = now_utc.date_naive();
    let year = today.year();
    let month = today.month();
    let lower = text.to_ascii_lowercase();

    // 0a. Explicit ISO calendar date: `YYYY-MM-DD` (e.g., "photos from 2025-06-15").
    let tokens = tokenize_with_spans(text);
    for &(tok, s0, e0) in &tokens {
        let parts: Vec<&str> = tok.split('-').collect();
        if parts.len() == 3 && parts[0].len() == 4 {
            if let (Ok(y), Ok(m), Ok(d)) = (
                parts[0].parse::<i32>(),
                parts[1].parse::<u32>(),
                parts[2].parse::<u32>(),
            ) {
                if (1970..=2100).contains(&y) {
                    if let Some(date) = NaiveDate::from_ymd_opt(y, m, d) {
                        let span_start = strip_optional_leading_prep(text, s0);
                        return (
                            Some(closed_date_range_ms(date, date)),
                            remove_span(text, span_start, e0),
                        );
                    }
                }
            }
        }
    }

    // 0b. Explicit "<Month> <D>, <YYYY>" or "<Month> <D> <YYYY>" (e.g., "June 15, 2025").
    for win in tokens.windows(3) {
        let (w0, s0, _) = win[0];
        let (w1, _, _) = win[1];
        let (w2, _, e2) = win[2];
        if let (Some(m_num), Some(y_num)) = (parse_month_name(w0), parse_year_token(w2)) {
            let day_clean = w1
                .trim_end_matches("st")
                .trim_end_matches("nd")
                .trim_end_matches("rd")
                .trim_end_matches("th");
            if let Ok(d_num) = day_clean.parse::<u32>() {
                if let Some(date) = NaiveDate::from_ymd_opt(y_num, m_num, d_num) {
                    let span_start = strip_optional_leading_prep(text, s0);
                    return (
                        Some(closed_date_range_ms(date, date)),
                        remove_span(text, span_start, e2),
                    );
                }
            }
        }
    }

    // 1. "last 30 days", "past two weeks", "last 2 years".
    if let Some((from, start, end)) = recent_period(&tokens, today) {
        let start = strip_optional_leading_prep(text, start);
        return (
            Some(closed_date_range_ms(from, today)),
            remove_span(text, start, end),
        );
    }

    // 1b. "older than N days/weeks/months/years" (e.g., "older than 2 years").
    for win in tokens.windows(4) {
        let (w0, s0, _) = win[0];
        let (w1, _, _) = win[1];
        let (w2, _, _) = win[2];
        let (w3, _, e3) = win[3];
        if w0.eq_ignore_ascii_case("older") && w1.eq_ignore_ascii_case("than") {
            if let Some(n) = small_quantity(w2) {
                if (1..=1000).contains(&n) {
                    let cutoff_opt = match w3.to_ascii_lowercase().as_str() {
                        "day" | "days" => Some(today - ChronoDuration::days(n)),
                        "week" | "weeks" => Some(today - ChronoDuration::days(n * 7)),
                        "month" | "months" => Some(today - ChronoDuration::days(n * 30)),
                        "year" | "years" => Some(today - ChronoDuration::days(n * 365)),
                        _ => None,
                    };
                    if let Some(cutoff) = cutoff_opt {
                        let (_, end_ms) = date_range_ms(cutoff, cutoff);
                        return (Some((None, Some(end_ms))), remove_span(text, s0, e3));
                    }
                }
            }
        }
    }

    // 1c. "N days/weeks/months/years ago" (e.g., "2 years ago", "3 weeks ago").
    for win in tokens.windows(3) {
        let (w0, s0, _) = win[0];
        let (w1, _, _) = win[1];
        let (w2, _, e2) = win[2];
        if w2.eq_ignore_ascii_case("ago") {
            if let Some(n) = small_quantity(w0) {
                if (1..=3650).contains(&n) {
                    let range_opt = match w1.to_ascii_lowercase().as_str() {
                        "day" | "days" => {
                            let d = today - ChronoDuration::days(n);
                            Some((d, d))
                        }
                        "week" | "weeks" => {
                            let end = today - ChronoDuration::days(n * 7);
                            let start = end - ChronoDuration::days(6);
                            Some((start, end))
                        }
                        "month" | "months" => {
                            let total = (year * 12 + (month as i32 - 1)) - (n as i32);
                            let ty = total.div_euclid(12);
                            let tm = (total.rem_euclid(12) + 1) as u32;
                            NaiveDate::from_ymd_opt(ty, tm, 1).map(|s| {
                                (
                                    s,
                                    NaiveDate::from_ymd_opt(ty, tm, days_in_month(ty, tm)).unwrap(),
                                )
                            })
                        }
                        "year" | "years" => {
                            let ty = year - (n as i32);
                            NaiveDate::from_ymd_opt(ty, 1, 1)
                                .zip(NaiveDate::from_ymd_opt(ty, 12, 31))
                        }
                        _ => None,
                    };
                    if let Some((d_start, d_end)) = range_opt {
                        let span_start = strip_optional_leading_prep(text, s0);
                        return (
                            Some(closed_date_range_ms(d_start, d_end)),
                            remove_span(text, span_start, e2),
                        );
                    }
                }
            }
        }
    }

    // 1d. Named weekday ("last Friday", "on Monday") so it never leaks into `location_query`.
    // Guard "on sun" (celestial sun, not Sunday); abbreviated "sun" only matches with "last".
    for win in tokens.windows(2) {
        let (w0, s0, _) = win[0];
        let (w1, _, e1) = win[1];
        let is_last = w0.eq_ignore_ascii_case("last");
        let is_on = w0.eq_ignore_ascii_case("on");
        if is_last || is_on {
            let target_wd = match w1.to_ascii_lowercase().as_str() {
                "monday" | "mon" => Some(chrono::Weekday::Mon),
                "tuesday" | "tue" | "tues" => Some(chrono::Weekday::Tue),
                "wednesday" | "wed" => Some(chrono::Weekday::Wed),
                "thursday" | "thu" | "thurs" => Some(chrono::Weekday::Thu),
                "friday" | "fri" => Some(chrono::Weekday::Fri),
                "saturday" | "sat" => Some(chrono::Weekday::Sat),
                "sunday" => Some(chrono::Weekday::Sun),
                "sun" if is_last => Some(chrono::Weekday::Sun),
                _ => None,
            };
            if let Some(wd) = target_wd {
                let today_num = today.weekday().num_days_from_monday() as i64;
                let target_num = wd.num_days_from_monday() as i64;
                let mut diff = (today_num - target_num).rem_euclid(7);
                if diff == 0 {
                    diff = 7;
                }
                let day = today - ChronoDuration::days(diff);
                let span_start = strip_optional_leading_prep(text, s0);
                return (
                    Some(closed_date_range_ms(day, day)),
                    remove_span(text, span_start, e1),
                );
            }
        }
    }

    // 1e. Year ranges: "from 2023 to 2025", "2023 to 2025", "2023-2025".
    // Skip ISO numeric ranges like "ISO 1600 to 2000" or "ISO 2000-2048".
    for win in tokens.windows(3) {
        let (w0, s0, _) = win[0];
        let (w1, _, _) = win[1];
        let (w2, _, e2) = win[2];
        if w1.eq_ignore_ascii_case("to") {
            let before = text[..s0].trim_end();
            if before.strip_suffix_ci_word("iso").is_some() || before.ends_with("iso") {
                continue;
            }
            if let (Some(y1), Some(y2)) = (parse_year_token(w0), parse_year_token(w2)) {
                let (lo, hi) = if y1 <= y2 { (y1, y2) } else { (y2, y1) };
                let start = NaiveDate::from_ymd_opt(lo, 1, 1).unwrap();
                let end = NaiveDate::from_ymd_opt(hi, 12, 31).unwrap();
                let span_start = strip_optional_leading_prep(text, s0);
                return (
                    Some(closed_date_range_ms(start, end)),
                    remove_span(text, span_start, e2),
                );
            }
        }
    }
    for &(tok, s0, e0) in &tokens {
        let before = text[..s0].trim_end();
        if before.strip_suffix_ci_word("iso").is_some() || before.ends_with("iso") {
            continue;
        }
        if let Some((lhs, rhs)) = tok.split_once('-') {
            if let (Some(y1), Some(y2)) = (parse_year_token(lhs), parse_year_token(rhs)) {
                let (lo, hi) = if y1 <= y2 { (y1, y2) } else { (y2, y1) };
                let start = NaiveDate::from_ymd_opt(lo, 1, 1).unwrap();
                let end = NaiveDate::from_ymd_opt(hi, 12, 31).unwrap();
                let span_start = strip_optional_leading_prep(text, s0);
                return (
                    Some(closed_date_range_ms(start, end)),
                    remove_span(text, span_start, e0),
                );
            }
        }
    }

    // 2. "between <Month1> and <Month2> [YYYY]" or "between <YYYY1> and <YYYY2>".
    for (idx, &(w, s, _)) in tokens.iter().enumerate() {
        if !w.eq_ignore_ascii_case("between") || idx + 3 >= tokens.len() {
            continue;
        }
        let (a_tok, _, _) = tokens[idx + 1];
        let (and_tok, _, _) = tokens[idx + 2];
        let (b_tok, _, b_end) = tokens[idx + 3];
        if !and_tok.eq_ignore_ascii_case("and") {
            continue;
        }
        if let (Some(y1), Some(y2)) = (parse_year_token(a_tok), parse_year_token(b_tok)) {
            let (lo, hi) = if y1 <= y2 { (y1, y2) } else { (y2, y1) };
            let start = NaiveDate::from_ymd_opt(lo, 1, 1).unwrap();
            let end = NaiveDate::from_ymd_opt(hi, 12, 31).unwrap();
            return (
                Some(closed_date_range_ms(start, end)),
                remove_span(text, s, b_end),
            );
        }
        if let (Some(m1), Some(m2)) = (parse_month_name(a_tok), parse_month_name(b_tok)) {
            let (target_y, end_span) = if idx + 4 < tokens.len() {
                if let Some(y_num) = parse_year_token(tokens[idx + 4].0) {
                    (y_num, tokens[idx + 4].2)
                } else {
                    (if m2 <= month { year } else { year - 1 }, b_end)
                }
            } else {
                (if m2 <= month { year } else { year - 1 }, b_end)
            };
            let (lo, hi) = if m1 <= m2 { (m1, m2) } else { (m2, m1) };
            let start = NaiveDate::from_ymd_opt(target_y, lo, 1).unwrap();
            let end = NaiveDate::from_ymd_opt(target_y, hi, days_in_month(target_y, hi)).unwrap();
            return (
                Some(closed_date_range_ms(start, end)),
                remove_span(text, s, end_span),
            );
        }
    }

    // 3. "before <Month/YYYY>" / "after <Month/YYYY>" / "since <Month/YYYY>" (open-ended bounds
    // so multi-turn `"before 2025"` -> `"after 2023"` merges cleanly into `[2024..2024]`).
    for (idx, &(w, s, _)) in tokens.iter().enumerate() {
        let is_before = w.eq_ignore_ascii_case("before");
        let is_after_exclusive = w.eq_ignore_ascii_case("after");
        let is_since = w.eq_ignore_ascii_case("since");
        if (!is_before && !is_after_exclusive && !is_since) || idx + 1 >= tokens.len() {
            continue;
        }
        let (next_w, _, next_e) = tokens[idx + 1];
        if let Some(y_num) = parse_year_token(next_w) {
            let bounds = if is_before {
                let end = NaiveDate::from_ymd_opt(y_num - 1, 12, 31).unwrap();
                let (_, end_ms) = date_range_ms(end, end);
                (None, Some(end_ms))
            } else if is_after_exclusive {
                let s_d = NaiveDate::from_ymd_opt(y_num + 1, 1, 1).unwrap();
                let (start_ms, _) = date_range_ms(s_d, s_d);
                (Some(start_ms), None)
            } else {
                let s_d = NaiveDate::from_ymd_opt(y_num, 1, 1).unwrap();
                let (start_ms, _) = date_range_ms(s_d, s_d);
                (Some(start_ms), None)
            };
            return (Some(bounds), remove_span(text, s, next_e));
        }
        if let Some(m_num) = parse_month_name(next_w) {
            let (target_y, span_end) = if idx + 2 < tokens.len() {
                if let Some(y_num) = parse_year_token(tokens[idx + 2].0) {
                    (y_num, tokens[idx + 2].2)
                } else {
                    (if m_num <= month { year } else { year - 1 }, next_e)
                }
            } else {
                (if m_num <= month { year } else { year - 1 }, next_e)
            };
            let bounds = if is_before {
                let first = NaiveDate::from_ymd_opt(target_y, m_num, 1).unwrap();
                let end = first.pred_opt().unwrap_or(first);
                let (_, end_ms) = date_range_ms(end, end);
                (None, Some(end_ms))
            } else if is_after_exclusive {
                let (ny, nm) = if m_num == 12 {
                    (target_y + 1, 1)
                } else {
                    (target_y, m_num + 1)
                };
                let s_d = NaiveDate::from_ymd_opt(ny, nm, 1).unwrap();
                let (start_ms, _) = date_range_ms(s_d, s_d);
                (Some(start_ms), None)
            } else {
                let s_d = NaiveDate::from_ymd_opt(target_y, m_num, 1).unwrap();
                let (start_ms, _) = date_range_ms(s_d, s_d);
                (Some(start_ms), None)
            };
            return (Some(bounds), remove_span(text, s, span_end));
        }
    }

    // 4. Relative phrases.
    let relative_phrases: &[(&str, DateRangeBuilder)] = &[
        ("last winter", |_, y, m| {
            let winter_end_year = if m >= 3 { y } else { y - 1 };
            let start = NaiveDate::from_ymd_opt(winter_end_year - 1, 12, 1).unwrap();
            let feb_days = days_in_month(winter_end_year, 2);
            let end = NaiveDate::from_ymd_opt(winter_end_year, 2, feb_days).unwrap();
            (start, end)
        }),
        ("last spring", |_, y, m| {
            let sy = if m >= 6 { y } else { y - 1 };
            (
                NaiveDate::from_ymd_opt(sy, 3, 1).unwrap(),
                NaiveDate::from_ymd_opt(sy, 5, 31).unwrap(),
            )
        }),
        ("last summer", |_, y, m| {
            let sy = if m >= 9 { y } else { y - 1 };
            (
                NaiveDate::from_ymd_opt(sy, 6, 1).unwrap(),
                NaiveDate::from_ymd_opt(sy, 8, 31).unwrap(),
            )
        }),
        ("last autumn", |_, y, m| {
            let sy = if m == 12 { y } else { y - 1 };
            (
                NaiveDate::from_ymd_opt(sy, 9, 1).unwrap(),
                NaiveDate::from_ymd_opt(sy, 11, 30).unwrap(),
            )
        }),
        ("last fall", |_, y, m| {
            let sy = if m == 12 { y } else { y - 1 };
            (
                NaiveDate::from_ymd_opt(sy, 9, 1).unwrap(),
                NaiveDate::from_ymd_opt(sy, 11, 30).unwrap(),
            )
        }),
        ("two months ago", |_, y, m| {
            let (py, pm) = shift_month(y, m, -2);
            (
                NaiveDate::from_ymd_opt(py, pm, 1).unwrap(),
                NaiveDate::from_ymd_opt(py, pm, days_in_month(py, pm)).unwrap(),
            )
        }),
        ("2 months ago", |_, y, m| {
            let (py, pm) = shift_month(y, m, -2);
            (
                NaiveDate::from_ymd_opt(py, pm, 1).unwrap(),
                NaiveDate::from_ymd_opt(py, pm, days_in_month(py, pm)).unwrap(),
            )
        }),
        ("last month", |_, y, m| {
            let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
            (
                NaiveDate::from_ymd_opt(py, pm, 1).unwrap(),
                NaiveDate::from_ymd_opt(py, pm, days_in_month(py, pm)).unwrap(),
            )
        }),
        ("this month", |_, y, m| {
            (
                NaiveDate::from_ymd_opt(y, m, 1).unwrap(),
                NaiveDate::from_ymd_opt(y, m, days_in_month(y, m)).unwrap(),
            )
        }),
        ("last weekend", |t, _, _| {
            let days_from_mon = t.weekday().num_days_from_monday() as i64;
            if days_from_mon == 6 {
                (t - ChronoDuration::days(1), t)
            } else {
                let sat = t - ChronoDuration::days(days_from_mon + 2);
                (sat, sat + ChronoDuration::days(1))
            }
        }),
        ("last week", |t, _, _| (t - ChronoDuration::days(7), t)),
        ("this week", |t, _, _| {
            let days_from_mon = t.weekday().num_days_from_monday() as i64;
            (t - ChronoDuration::days(days_from_mon), t)
        }),
        ("last year", |_, y, _| {
            (
                NaiveDate::from_ymd_opt(y - 1, 1, 1).unwrap(),
                NaiveDate::from_ymd_opt(y - 1, 12, 31).unwrap(),
            )
        }),
        ("this year", |_, y, _| {
            (
                NaiveDate::from_ymd_opt(y, 1, 1).unwrap(),
                NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            )
        }),
        ("yesterday", |t, _, _| {
            let yday = t - ChronoDuration::days(1);
            (yday, yday)
        }),
        ("today", |t, _, _| (t, t)),
    ];

    for (phrase, calc) in relative_phrases {
        if let Some((start, end)) = find_word_phrase_ci(text, phrase) {
            let span_start = strip_optional_leading_prep(text, start);
            let (d_start, d_end) = calc(today, year, month);
            // Consume the possessive in "last year's photos" so a stray
            // letter does not become a text or image embedding query.
            let end = ["'s", "’s"]
                .into_iter()
                .find_map(|suffix| {
                    let tail = text[end..].strip_prefix(suffix)?;
                    tail.chars()
                        .next()
                        .is_none_or(|ch| !is_word_char(ch))
                        .then_some(end + suffix.len())
                })
                .unwrap_or(end);
            return (
                Some(closed_date_range_ms(d_start, d_end)),
                remove_span(text, span_start, end),
            );
        }
    }

    // 5. Christmas / Xmas (+ optional explicit year).
    for holiday in ["christmas", "xmas"] {
        if let Some((start, end)) = find_word_phrase_ci(text, holiday) {
            let cy = crate::chat::sidecar::extract_explicit_year(&lower).unwrap_or(
                if today.month() == 12 && today.day() >= 24 {
                    year
                } else {
                    year - 1
                },
            );
            let d_start = NaiveDate::from_ymd_opt(cy, 12, 24).unwrap();
            let d_end = NaiveDate::from_ymd_opt(cy, 12, 26).unwrap();
            let span_start = strip_optional_leading_prep(text, start);
            let mut cleaned = remove_span(text, span_start, end);
            let cy_str = cy.to_string();
            let (_, next) = strip_phrase_ci(&cleaned, &cy_str);
            cleaned = next;
            return (Some(closed_date_range_ms(d_start, d_end)), cleaned);
        }
    }

    // 6. Standalone seasons (+ optional explicit year like "summer 2025").
    // Guard non-season visual compounds like "hot spring", "free fall", "waterfall".
    let is_non_season_compound = [
        "hot spring",
        "hot springs",
        "spring water",
        "bed spring",
        "coil spring",
        "free fall",
        "water fall",
        "waterfall",
    ]
    .iter()
    .any(|p| lower.contains(p));
    if !is_non_season_compound {
        if let Some((from_ms, to_ms)) = season_date_range_ms(&lower, now_utc) {
            let mut cleaned = text.to_string();
            for s_word in ["summer", "spring", "autumn", "fall", "winter"] {
                if let Some((start, end)) = find_word_phrase_ci(&cleaned, s_word) {
                    let span_start = strip_optional_leading_prep(&cleaned, start);
                    cleaned = remove_span(&cleaned, span_start, end);
                    break;
                }
            }
            if let Some(ey) = crate::chat::sidecar::extract_explicit_year(&lower) {
                let ey_str = ey.to_string();
                let (_, next) = strip_phrase_ci(&cleaned, &ey_str);
                cleaned = next;
            }
            return (Some((Some(from_ms), Some(to_ms))), cleaned);
        }
    }

    // 7. "<Month> <YYYY>" e.g. "March 2025".
    for pair in tokens.windows(2) {
        let (w1, s1, _e1) = &pair[0];
        let (w2, _s2, e2) = &pair[1];
        if let (Some(m_num), Some(y_num)) = (parse_month_name(w1), parse_year_token(w2)) {
            let span_start = strip_optional_leading_prep(text, *s1);
            let start = NaiveDate::from_ymd_opt(y_num, m_num, 1).unwrap();
            let end = NaiveDate::from_ymd_opt(y_num, m_num, days_in_month(y_num, m_num)).unwrap();
            return (
                Some(closed_date_range_ms(start, end)),
                remove_span(text, span_start, *e2),
            );
        }
    }

    // 8. "in YYYY" / "from YYYY" / "during YYYY" or standalone 4-digit year.
    // Skip 4-digit numbers preceded by "iso" or "1/" (e.g. "ISO 2000", "1/2000"), or part of a
    // known folder name present in the query (e.g. "Japan 2024" / "CS Grad Pics 2026").
    let folder_contains_span = |s: usize, e: usize| -> bool {
        known_folders.iter().any(|f| {
            let name = strip_folder_count(f);
            !name.is_empty()
                && find_word_phrase_ci(text, name).is_some_and(|(fs, fe)| s >= fs && e <= fe)
        })
    };
    for (word, s, e) in &tokens {
        if let Some(y_num) = parse_year_token(word) {
            let before = text[..*s].trim_end();
            if before.ends_with('/')
                || before.strip_suffix_ci_word("iso").is_some()
                || before.ends_with("iso")
                || before.strip_suffix_ci_word("to").is_some()
                    && before[..before.len().saturating_sub(2)]
                        .to_ascii_lowercase()
                        .contains("iso")
                || folder_contains_span(*s, *e)
            {
                continue;
            }
            let span_start = strip_optional_leading_prep(text, *s);
            let start = NaiveDate::from_ymd_opt(y_num, 1, 1).unwrap();
            let end = NaiveDate::from_ymd_opt(y_num, 12, 31).unwrap();
            return (
                Some(closed_date_range_ms(start, end)),
                remove_span(text, span_start, *e),
            );
        }
    }

    // 9. Standalone month name ("in June", "October") -> most recent occurrence of that month.
    // Skip tokens matching a known person name (e.g. "photos of April", "photos of May", "June").
    for (word, s, e) in &tokens {
        if let Some(m_num) = parse_month_name(word) {
            let matches_known_person = known_people.iter().any(|p| {
                let first = p.split_whitespace().next().unwrap_or(p);
                first.eq_ignore_ascii_case(word) || p.eq_ignore_ascii_case(word)
            });
            if matches_known_person || folder_contains_span(*s, *e) {
                continue;
            }
            let prefix_before = text[..*s].trim_end();
            let has_prep = ["in", "during", "from", "of", "on"]
                .iter()
                .any(|p| prefix_before.strip_suffix_ci_word(p).is_some());
            if word.eq_ignore_ascii_case("may") && !has_prep {
                continue;
            }
            let target_year = if m_num <= month { year } else { year - 1 };
            let span_start = strip_optional_leading_prep(text, *s);
            let start = NaiveDate::from_ymd_opt(target_year, m_num, 1).unwrap();
            let end =
                NaiveDate::from_ymd_opt(target_year, m_num, days_in_month(target_year, m_num))
                    .unwrap();
            return (
                Some(closed_date_range_ms(start, end)),
                remove_span(text, span_start, *e),
            );
        }
    }

    (None, text.to_string())
}

fn parse_year_token(tok: &str) -> Option<i32> {
    if tok.len() != 4 || !tok.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let y: i32 = tok.parse().ok()?;
    if (1970..=2099).contains(&y) {
        Some(y)
    } else {
        None
    }
}

fn tokenize_with_spans(text: &str) -> Vec<(&str, usize, usize)> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    let bytes = text.as_bytes();
    while idx < bytes.len() {
        while idx < bytes.len() {
            let ch = text[idx..].chars().next().unwrap();
            if ch.is_alphanumeric() {
                break;
            }
            idx += ch.len_utf8();
        }
        if idx >= bytes.len() {
            break;
        }
        let start = idx;
        while idx < bytes.len() {
            let ch = text[idx..].chars().next().unwrap();
            if !ch.is_alphanumeric() && ch != '-' && ch != '_' {
                break;
            }
            idx += ch.len_utf8();
        }
        out.push((&text[start..idx], start, idx));
    }
    out
}

fn extract_excluded_location(text: &str, known_folders: &[String]) -> (Option<String>, String) {
    for trigger in [
        "not from",
        "not at",
        "not in",
        "except at",
        "except in",
        "except from",
        "excluding",
        "except",
    ] {
        if let Some((start, end)) = find_word_phrase_ci(text, trigger) {
            let after = text[end..].trim_start();
            let after_offset = text.len() - after.len();
            let (raw_place, consumed) = take_clause_tokens(after, 3, CLAUSE_STOP_BOUNDARIES);
            let place = clean_location_candidate(&raw_place);
            if !place.is_empty() && is_plausible_location(&place, known_folders) {
                return (
                    Some(place),
                    remove_span(text, start, after_offset + consumed),
                );
            }
        }
    }
    (None, text.to_string())
}

/// A count attached to "people" or "faces" describes the group size, not
/// how many results to return. Keep unrelated numbers out of this filter.
fn numbered_faces(text: &str) -> Option<(Option<u32>, Option<u32>, String)> {
    let tokens = tokenize_with_spans(text);
    for pair in tokens.windows(2) {
        let (word, start, end) = pair[0];
        let (unit, unit_start, unit_end) = pair[1];
        if !matches!(
            unit.to_ascii_lowercase().as_str(),
            "people" | "person" | "face" | "faces"
        ) {
            continue;
        }
        let Some(value) = small_quantity(word)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| (1..=1000).contains(&n))
        else {
            continue;
        };
        let gap = text[end..unit_start].trim();
        if !matches!(gap, "" | "+") {
            continue;
        }
        let prefix = text[..start].trim_end();
        // Do not silently turn one end of a range into an exact count.
        if ["or", "to", "without", "not", "except", "between"]
            .iter()
            .any(|p| prefix.strip_suffix_ci_word(p).is_some())
        {
            continue;
        }
        let cmp = [
            ("at least", Some(value), None),
            ("at most", None, Some(value)),
            ("up to", None, Some(value)),
            ("more than", Some(value + 1), None),
            ("over", Some(value + 1), None),
            ("less than", None, Some(value - 1)),
            ("fewer than", None, Some(value - 1)),
            ("under", None, Some(value - 1)),
            ("exactly", Some(value), Some(value)),
        ];
        let (start, min, max) = cmp
            .into_iter()
            .find_map(|(s, min, max)| {
                prefix
                    .strip_suffix_ci_word(s)
                    .map(|before| (before.len(), min, max))
            })
            .unwrap_or((start, Some(value), (gap != "+").then_some(value)));
        if max == Some(0) {
            continue;
        }
        return Some((min, max, remove_span(text, start, unit_end)));
    }
    None
}

fn extract_face_counts(text: &str, has_named_person: bool) -> (Option<u32>, Option<u32>, String) {
    let mut current = text.to_string();
    for phrase in [
        "by themselves",
        "by himself",
        "by herself",
        "solo shot",
        "solo photo",
        "solo",
    ] {
        let (found, next) = strip_phrase_ci(&current, phrase);
        if found {
            current = next;
            let min_f = if has_named_person { None } else { Some(1) };
            return (min_f, Some(1), current);
        }
    }
    if has_named_person {
        for phrase in [
            "alone",
            "and no one else",
            "and nobody else",
            "with no one else",
            "no one else",
        ] {
            let (found, next) = strip_phrase_ci(&current, phrase);
            if found {
                return (None, Some(1), next);
            }
        }
    }
    if let Some(bounds) = numbered_faces(&current) {
        return bounds;
    }
    let (couple, next) = strip_phrase_ci(&current, "couple");
    if couple {
        return (Some(2), Some(2), next);
    }
    for phrase in [
        "group shots",
        "group shot",
        "group photos",
        "group photo",
        "group pics",
        "group pic",
        "crowd",
    ] {
        let (found, next) = strip_phrase_ci(&current, phrase);
        if found {
            return (Some(3), None, next);
        }
    }
    (None, None, current)
}

/// Preserve the fraction in "0.5s". General word tokenization splits on
/// punctuation and would silently turn that exposure into five seconds.
fn seconds_span(text: &str) -> Option<(usize, usize, f64)> {
    for (end, _) in text.match_indices(['s', 'S']) {
        let prefix = text[..end].trim_end();
        let start = decimal_start(prefix);
        if start == prefix.len()
            || prefix[..start]
                .chars()
                .next_back()
                .is_some_and(|c| is_word_char(c) || c == '/')
        {
            continue;
        }
        let suffix = &text[end..];
        let unit = suffix.split(|c: char| !c.is_alphabetic()).next()?;
        if !matches!(
            unit.to_ascii_lowercase().as_str(),
            "s" | "sec" | "secs" | "second" | "seconds"
        ) || suffix[unit.len()..]
            .chars()
            .next()
            .is_some_and(is_word_char)
        {
            continue;
        }
        if let Ok(sec) = prefix[start..].parse::<f64>() {
            if (0.1..=600.0).contains(&sec) {
                return Some((start, end + unit.len(), sec));
            }
        }
    }
    None
}

// trim_end_matches returns a valid UTF-8 boundary even when an accented
// letter, a symbol, or a nonbreaking space is adjacent to the number.
fn decimal_start(prefix: &str) -> usize {
    prefix
        .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .len()
}

fn extract_exif_filters(text: &str, turn: &mut RouterPlan) -> String {
    let mut current = text.to_string();
    let lower = current.to_ascii_lowercase();

    let has_upper_word = |prefix: &str| {
        let p = prefix.trim_end().to_ascii_lowercase();
        p.ends_with("under")
            || p.ends_with("below")
            || p.ends_with("less than")
            || p.ends_with("wider than")
            || p.ends_with("shorter than")
            || p.ends_with("faster than")
            || p.ends_with("<=")
            || p.ends_with('<')
    };
    let has_lower_word = |prefix: &str| {
        let p = prefix.trim_end().to_ascii_lowercase();
        p.ends_with("over")
            || p.ends_with("above")
            || p.ends_with("more than")
            || p.ends_with("at least")
            || p.ends_with("longer than")
            || p.ends_with("narrower than")
            || p.ends_with("slower than")
            || p.ends_with("higher than")
            || p.ends_with(">=")
            || p.ends_with('>')
    };

    // 1. Focal length numeric (e.g., "12mm", "under 24mm", "over 100mm", "24-70mm", "50mm+").
    let focal_scan = current.clone();
    let mut focal_matches: Vec<(usize, usize, f64, bool, bool)> = Vec::new();
    for (idx, _) in focal_scan.to_ascii_lowercase().match_indices("mm") {
        let before = &focal_scan[..idx];
        let num_start = decimal_start(before);
        let num_str = &before[num_start..];
        if num_str.is_empty() || !num_str.chars().any(|c| c.is_ascii_digit()) {
            continue;
        }
        let after_end = idx + 2;
        if focal_scan[after_end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        {
            continue;
        }
        if let Ok(val) = num_str.parse::<f64>() {
            if (4.0..=2000.0).contains(&val) {
                let plus_end = if focal_scan[after_end..].starts_with('+') {
                    after_end + 1
                } else {
                    after_end
                };
                let prefix = &focal_scan[..num_start];
                let is_upper = has_upper_word(prefix);
                let is_lower = has_lower_word(prefix) || plus_end > after_end;
                focal_matches.push((num_start, plus_end, val, is_lower, is_upper));
            }
        }
    }
    if focal_matches.len() >= 2 {
        let (s1, e1, v1, _, _) = focal_matches[0];
        let (s2, e2, v2, _, _) = focal_matches[1];
        let between = current[e1..s2].trim().to_ascii_lowercase();
        if between == "to" || between == "-" || between == "and" {
            let (lo, hi) = if v1 <= v2 { (v1, v2) } else { (v2, v1) };
            turn.focal_length_min_mm = Some(lo);
            turn.focal_length_max_mm = Some(hi);
            let span_start = strip_optional_leading_prep(&current, s1);
            current = remove_span(&current, span_start, e2);
        }
    }
    if turn.focal_length_min_mm.is_none() && turn.focal_length_max_mm.is_none() {
        if let Some(&(s, e, val, is_lower, is_upper)) = focal_matches.first() {
            // Handle "24-70mm" range attached immediately before the matched number
            let mut range_handled = false;
            if s >= 2 && current.as_bytes()[s - 1] == b'-' {
                let before_dash = &current[..s - 1];
                let lo_start = decimal_start(before_dash);
                if let Ok(lo_val) = before_dash[lo_start..].parse::<f64>() {
                    if (4.0..=2000.0).contains(&lo_val) {
                        let (lo, hi) = if lo_val <= val {
                            (lo_val, val)
                        } else {
                            (val, lo_val)
                        };
                        turn.focal_length_min_mm = Some(lo);
                        turn.focal_length_max_mm = Some(hi);
                        let span_start = strip_optional_leading_prep(&current, lo_start);
                        current = remove_span(&current, span_start, e);
                        range_handled = true;
                    }
                }
            }
            if !range_handled {
                let after_lower = current[e..].trim_start().to_ascii_lowercase();
                let suffix_lower = after_lower.starts_with("or more")
                    || after_lower.starts_with("or longer")
                    || after_lower.starts_with("or higher");
                let suffix_upper = after_lower.starts_with("or less")
                    || after_lower.starts_with("or wider")
                    || after_lower.starts_with("or shorter");
                if is_lower || suffix_lower {
                    turn.focal_length_min_mm = Some(val);
                } else if is_upper || suffix_upper {
                    turn.focal_length_max_mm = Some(val);
                } else {
                    turn.focal_length_min_mm = Some(val);
                    turn.focal_length_max_mm = Some(val);
                }
                let span_start = strip_optional_leading_prep(&current, s);
                current = remove_span(&current, span_start, e);
            }
        }
    }
    // A redundant adjective in "wide-angle photos under 24mm" should
    // neither replace the tighter numeric limit nor become a scene query.
    for (phrase, min_mm, max_mm) in [
        ("ultrawide", None, Some(20.0)),
        ("ultra-wide", None, Some(20.0)),
        ("ultra wide", None, Some(20.0)),
        ("fisheye", None, Some(16.0)),
        ("wide angle", None, Some(28.0)),
        ("wide-angle", None, Some(28.0)),
        ("telephoto", Some(85.0), None),
    ] {
        if !lower.contains(phrase) {
            continue;
        }
        let Some((start, end)) = find_word_phrase_ci(&current, phrase) else {
            continue;
        };
        if turn.focal_length_min_mm.is_none() && turn.focal_length_max_mm.is_none() {
            turn.focal_length_min_mm = min_mm;
            turn.focal_length_max_mm = max_mm;
        } else if !min_mm
            .zip(turn.focal_length_min_mm)
            .is_some_and(|(lo, n)| n >= lo)
            && !max_mm
                .zip(turn.focal_length_max_mm)
                .is_some_and(|(hi, n)| n <= hi)
        {
            // Conflicting descriptions and numbers may need interpretation.
            break;
        }
        current = remove_span(&current, start, end);
        break;
    }

    // 2. Aperture numeric ("f/1.4", "f1.8", "wider than f/2", "f/8 or narrower") or qualitative ("wide open", "bokeh").
    let ap_scan = current.clone();
    let ap_lower = ap_scan.to_ascii_lowercase();
    let mut ap_found = false;
    for (idx, _) in ap_lower.match_indices('f') {
        let left_ok = idx == 0
            || ap_scan[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        if !left_ok {
            continue;
        }
        let rest = &ap_scan[idx + 1..];
        let (has_slash, num_offset, num_slice) = if let Some(after_slash) = rest.strip_prefix('/') {
            (true, idx + 2, after_slash)
        } else if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            (false, idx + 1, rest)
        } else {
            continue;
        };
        let num_len = num_slice
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(num_slice.len());
        if num_len == 0 {
            continue;
        }
        let end = num_offset + num_len;
        // Guard against non-aperture tokens like "F14A", "F1 car", "F16 jet", "F22 raptor".
        if ap_scan[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric())
        {
            continue;
        }
        let num_str = &num_slice[..num_len];
        if !has_slash && !num_str.contains('.') {
            let next_word = ap_scan[end..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase();
            if matches!(
                next_word.as_str(),
                "car"
                    | "cars"
                    | "race"
                    | "racing"
                    | "grand"
                    | "prix"
                    | "driver"
                    | "track"
                    | "jet"
                    | "jets"
                    | "fighter"
                    | "raptor"
                    | "eagle"
                    | "hornet"
                    | "tomcat"
                    | "falcon"
                    | "plane"
                    | "aircraft"
                    | "key"
            ) {
                continue;
            }
        }
        if let Ok(val) = num_str.parse::<f64>() {
            if (0.7..=64.0).contains(&val) {
                let prefix = &ap_scan[..idx];
                let after = ap_scan[end..].trim_start().to_ascii_lowercase();
                if has_upper_word(prefix)
                    || after.starts_with("or wider")
                    || after.starts_with("or lower")
                {
                    turn.aperture_max_f = Some(val);
                } else if has_lower_word(prefix)
                    || after.starts_with("or narrower")
                    || after.starts_with("or higher")
                {
                    turn.aperture_min_f = Some(val);
                } else {
                    turn.aperture_min_f = Some(val);
                    turn.aperture_max_f = Some(val);
                }
                let span_start = strip_optional_leading_prep(&current, idx);
                current = remove_span(&current, span_start, end);
                ap_found = true;
                break;
            }
        }
    }
    if !ap_found {
        for phrase in [
            "shallow depth of field",
            "blurry background",
            "wide open",
            "wide-open",
            "bokeh",
        ] {
            let (found, next) = strip_phrase_ci(&current, phrase);
            if found {
                turn.aperture_max_f = Some(2.0);
                current = next;
                break;
            }
        }
    }

    // 3. ISO numeric ("ISO 6400", "ISO 3200+", "over ISO 1600") or qualitative ("high ISO", "grainy", "low ISO").
    if let Some((start, end)) = find_word_phrase_ci(&current, "iso") {
        let after = current[end..].trim_start();
        let after_offset = current.len() - after.len();
        let digits_len = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        if digits_len > 0 {
            if let Ok(val) = after[..digits_len].parse::<u32>() {
                if (25..=1_000_000).contains(&val) {
                    let plus = after[digits_len..].starts_with('+');
                    let num_end = after_offset + digits_len + usize::from(plus);
                    let prefix = &current[..start];
                    let tail = current[num_end..].trim_start().to_ascii_lowercase();
                    if plus
                        || has_lower_word(prefix)
                        || tail.starts_with("or higher")
                        || tail.starts_with("or more")
                    {
                        turn.iso_min = Some(val);
                    } else if has_upper_word(prefix)
                        || tail.starts_with("or lower")
                        || tail.starts_with("or less")
                    {
                        turn.iso_max = Some(val);
                    } else {
                        turn.iso_min = Some(val);
                        turn.iso_max = Some(val);
                    }
                    let span_start = strip_optional_leading_prep(&current, start);
                    current = remove_span(&current, span_start, num_end);
                }
            }
        }
    }
    if turn.iso_min.is_none() && turn.iso_max.is_none() {
        for phrase in ["high iso", "grainy", "noisy"] {
            let (found, next) = strip_phrase_ci(&current, phrase);
            if found {
                turn.iso_min = Some(3200);
                current = next;
                break;
            }
        }
    }
    if turn.iso_min.is_none() && turn.iso_max.is_none() {
        for phrase in ["low iso", "base iso"] {
            let (found, next) = strip_phrase_ci(&current, phrase);
            if found {
                turn.iso_max = Some(200);
                current = next;
                break;
            }
        }
    }

    // 4. Shutter speed ("1/1000s", "1/500", "2s", "long exposure", "silky", "slow shutter").
    let sh_scan = current.clone();
    let mut sh_found = false;
    if let Some(idx) = sh_scan.find("1/") {
        let left_ok = idx == 0
            || sh_scan[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        if left_ok {
            let after_slash = &sh_scan[idx + 2..];
            let d_len = after_slash
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(after_slash.len());
            if d_len > 0 {
                if let Ok(denom) = after_slash[..d_len].parse::<f64>() {
                    if (2.0..=64000.0).contains(&denom) {
                        let mut end = idx + 2 + d_len;
                        if sh_scan[end..].starts_with('s')
                            && !sh_scan[end + 1..]
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_alphabetic())
                        {
                            end += 1;
                        }
                        let sec = 1.0 / denom;
                        let prefix = &sh_scan[..idx];
                        let tail = sh_scan[end..].trim_start().to_ascii_lowercase();
                        if has_upper_word(prefix)
                            || tail.starts_with("or faster")
                            || lower.contains("fast shutter")
                        {
                            turn.shutter_speed_max_sec = Some(sec);
                        } else if has_lower_word(prefix)
                            || tail.starts_with("or slower")
                            || tail.starts_with("or longer")
                        {
                            turn.shutter_speed_min_sec = Some(sec);
                        } else {
                            turn.shutter_speed_min_sec = Some(sec);
                            turn.shutter_speed_max_sec = Some(sec);
                        }
                        let span_start = strip_optional_leading_prep(&current, idx);
                        current = remove_span(&current, span_start, end);
                        sh_found = true;
                    }
                }
            }
        }
    }
    if !sh_found {
        if let Some((start, mut end, sec)) = seconds_span(&current) {
            let prefix = &current[..start];
            let tail = current[end..].trim_start().to_ascii_lowercase();
            if has_upper_word(prefix) || tail.starts_with("or faster") {
                turn.shutter_speed_max_sec = Some(sec);
            } else if has_lower_word(prefix)
                || tail.starts_with("or slower")
                || tail.starts_with("or longer")
            {
                turn.shutter_speed_min_sec = Some(sec);
            } else {
                turn.shutter_speed_min_sec = Some(sec);
                turn.shutter_speed_max_sec = Some(sec);
            }
            for suffix in ["shutter speed", "shutter", "exposures", "exposure"] {
                if tail.starts_with(suffix)
                    && tail[suffix.len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| !is_word_char(c))
                {
                    end = current.len() - tail.len() + suffix.len();
                    break;
                }
            }
            current = remove_span(&current, strip_optional_leading_prep(&current, start), end);
            sh_found = true;
        }
    }
    if !sh_found {
        for phrase in ["long exposures", "long exposure", "slow shutter", "silky"] {
            let (found, next) = strip_phrase_ci(&current, phrase);
            if found {
                turn.shutter_speed_min_sec = Some(0.25);
                current = next;
                break;
            }
        }
    }

    // Clean stray comparison qualifiers left behind when EXIF filters were consumed.
    if turn.focal_length_min_mm.is_some()
        || turn.focal_length_max_mm.is_some()
        || turn.aperture_min_f.is_some()
        || turn.aperture_max_f.is_some()
        || turn.iso_min.is_some()
        || turn.iso_max.is_some()
        || turn.shutter_speed_min_sec.is_some()
        || turn.shutter_speed_max_sec.is_some()
    {
        for stray in [
            "or faster",
            "or slower",
            "or longer",
            "or wider",
            "or narrower",
            "or higher",
            "or lower",
            "or more",
            "or less",
            "wider than",
            "narrower than",
            "faster than",
            "slower than",
            "longer than",
            "shorter than",
            "higher than",
            "lower than",
            "more than",
            "less than",
            "at least",
            "under",
            "over",
            "above",
            "below",
        ] {
            let (found, next) = strip_phrase_ci(&current, stray);
            if found {
                current = next;
            }
        }
    }

    current
}

fn extract_orientation(text: &str) -> (Option<String>, String) {
    let patterns: &[(&str, &str)] = &[
        ("panoramas", "panorama"),
        ("panorama", "panorama"),
        ("panoramic", "panorama"),
        ("pano", "panorama"),
        ("phone wallpapers", "portrait"),
        ("phone wallpaper", "portrait"),
        ("phone background", "portrait"),
        ("lock screen", "portrait"),
        ("portrait orientation", "portrait"),
        ("portrait mode", "portrait"),
        ("only portrait", "portrait"),
        ("portrait only", "portrait"),
        ("vertical", "portrait"),
        ("desktop wallpapers", "landscape"),
        ("desktop wallpaper", "landscape"),
        ("desktop background", "landscape"),
        ("only landscape", "landscape"),
        ("landscape only", "landscape"),
        ("landscape orientation", "landscape"),
        ("horizontal", "landscape"),
        ("square", "square"),
        ("1:1", "square"),
    ];
    for &(phrase, orient) in patterns {
        let (found, next) = strip_phrase_ci(text, phrase);
        if found {
            return (Some(orient.to_string()), next);
        }
    }
    (None, text.to_string())
}

fn extract_sort_by(text: &str) -> (Option<String>, String) {
    let patterns: &[(&str, &str)] = &[
        ("widest aperture", "aperture_asc"),
        ("widest angle", "focal_asc"),
        ("widest lens", "focal_asc"),
        ("widest shot", "focal_asc"),
        ("widest", "focal_asc"),
        ("most zoomed in", "focal_desc"),
        ("most zoomed", "focal_desc"),
        ("longest lens", "focal_desc"),
        ("highest iso", "iso_desc"),
        ("noisiest", "iso_desc"),
        ("lowest iso", "iso_asc"),
        ("cleanest iso", "iso_asc"),
        ("fastest shutter", "shutter_asc"),
        ("longest exposure", "shutter_desc"),
        ("slowest shutter", "shutter_desc"),
        ("longest videos", "duration_desc"),
        ("longest video", "duration_desc"),
        ("oldest", "capture_asc"),
        ("earliest", "capture_asc"),
        ("newest", "capture_desc"),
        ("latest", "capture_desc"),
        ("most recent", "capture_desc"),
        ("recent", "capture_desc"),
        ("recently", "capture_desc"),
    ];
    for &(phrase, sort_key) in patterns {
        let (found, next) = strip_phrase_ci(text, phrase);
        if found {
            return (Some(sort_key.to_string()), next);
        }
    }
    (None, text.to_string())
}

const CLAUSE_STOP_BOUNDARIES: &[&str] = &[
    "in",
    "from",
    "at",
    "with",
    "shot",
    "taken",
    "camera",
    "tagged",
    "tag",
    "last",
    "this",
    "only",
    "favorite",
    "favorites",
    "favourite",
    "favourites",
    "starred",
    "video",
    "videos",
    "photo",
    "photos",
    "pictures",
    "live",
    "motion",
    "raw",
    "today",
    "yesterday",
    "receipt",
    "receipts",
    "invoice",
    "invoices",
    "document",
    "documents",
];

const OCR_STOP_BOUNDARIES: &[&str] = &[
    "in",
    "from",
    "at",
    "with",
    "shot",
    "taken",
    "tagged",
    "last",
    "this",
    "only",
    "today",
    "yesterday",
];

fn take_clause_tokens(after: &str, max_tokens: usize, stop_words: &[&str]) -> (String, usize) {
    let mut parts = Vec::new();
    let mut consumed = 0usize;
    let mut pos = 0usize;

    while pos < after.len() && parts.len() < max_tokens {
        while pos < after.len() && after[pos..].starts_with(char::is_whitespace) {
            let ch = after[pos..].chars().next().unwrap();
            pos += ch.len_utf8();
        }
        if pos >= after.len() {
            break;
        }
        let first = after[pos..].chars().next().unwrap();
        if matches!(first, ',' | '.' | ';' | '!' | '?' | ')') {
            break;
        }

        let tok_start = pos;
        while pos < after.len() {
            let ch = after[pos..].chars().next().unwrap();
            if ch.is_whitespace() || matches!(ch, ',' | '.' | ';' | '!' | '?' | ')') {
                break;
            }
            pos += ch.len_utf8();
        }
        let raw_tok = &after[tok_start..pos];
        let clean_tok = raw_tok
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '+');
        if clean_tok.is_empty() {
            break;
        }
        let lower = clean_tok.to_ascii_lowercase();
        if stop_words.contains(&lower.as_str()) {
            break;
        }
        parts.push(clean_tok.to_string());
        consumed = pos;
    }

    (parts.join(" "), consumed)
}

// Consume complete camera and lens names before looking for apertures or
// focal lengths. Shared with the shortcut check so the two routes agree.
fn extract_equipment(text: &str, input: &ChatTurnInput, turn: &mut RouterPlan) -> String {
    let (lens, rest) = extract_known_lens(text, &input.known_lenses);
    let (camera, rest) = extract_known_camera(&rest, &input.known_cameras);
    turn.lens_model = lens;
    turn.camera_model = camera;
    extract_exif_filters(&rest, turn)
}

fn extract_known_lens(text: &str, known_lenses: &[String]) -> (Option<String>, String) {
    let mut sorted: Vec<&str> = known_lenses
        .iter()
        .map(|s| strip_folder_count(s))
        .filter(|s| !s.is_empty())
        .collect();
    sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    for lens in &sorted {
        if let Some((s, e)) = find_word_phrase_ci(text, lens) {
            let span_start = strip_optional_leading_prep(text, s);
            return (Some((*lens).to_string()), remove_span(text, span_start, e));
        }
    }
    (None, text.to_string())
}

fn extract_known_camera(text: &str, known_cameras: &[String]) -> (Option<String>, String) {
    // 1. Direct match against known cameras in the user's library (longest-first).
    let mut sorted: Vec<&str> = known_cameras
        .iter()
        .map(|s| strip_folder_count(s))
        .filter(|s| !s.is_empty())
        .collect();
    sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    for cam in &sorted {
        if let Some((start, end)) = find_word_phrase_ci(text, cam) {
            let prefix = text[..start].trim_end();
            let prefix = ["the", "my", "a", "an"]
                .iter()
                .find_map(|article| prefix.strip_suffix_ci_word(article))
                .unwrap_or(prefix)
                .trim_end();
            let mut span_start = start;
            for trig in [
                "shot on",
                "shot with",
                "taken on",
                "taken with",
                "with",
                "on",
                "camera",
            ] {
                if let Some(stripped) = prefix.strip_suffix_ci_word(trig) {
                    span_start = stripped.len();
                    break;
                }
            }
            return (Some((*cam).to_string()), remove_span(text, span_start, end));
        }
    }
    (None, text.to_string())
}

fn extract_camera_fallback(text: &str) -> (Option<String>, String) {
    // 2. Explicit camera phrasing ("shot on Fujifilm X100VI", "taken on my iPhone", "shot with Sony").
    // Runs AFTER `extract_exif_filters` so EXIF phrases like "shot with over 100mm" or "shot with
    // high ISO" have already been consumed.
    for trigger in ["shot on", "shot with", "taken on", "taken with", "camera"] {
        if let Some((start, end)) = find_word_phrase_ci(text, trigger) {
            if trigger == "camera" {
                let before = text[..start].trim_end().to_ascii_lowercase();
                if before.ends_with("at")
                    || before.ends_with("at the")
                    || before.ends_with("into the")
                    || before.ends_with("to the")
                {
                    continue;
                }
            }
            let after = text[end..].trim_start();
            let after_offset = text.len() - after.len();
            let (raw_cam, consumed) = take_clause_tokens(after, 4, CLAUSE_STOP_BOUNDARIES);
            let mut cam = raw_cam.trim();
            for prefix in ["my ", "the ", "a ", "an ", "our ", "this "] {
                if cam
                    .get(..prefix.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
                {
                    cam = cam[prefix.len()..].trim_start();
                    break;
                }
            }
            if !cam.is_empty() && !cam.eq_ignore_ascii_case("phone") {
                let first_tok = cam
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let looks_like_exif_or_non_cam = first_tok.ends_with("mm")
                    || first_tok.starts_with("f/")
                    || first_tok == "iso"
                    || matches!(
                        first_tok.as_str(),
                        "over"
                            | "under"
                            | "above"
                            | "below"
                            | "more"
                            | "less"
                            | "high"
                            | "low"
                            | "wide"
                            | "narrow"
                            | "slow"
                            | "fast"
                            | "long"
                            | "short"
                            | "a"
                            | "an"
                            | "the"
                            | "my"
                            | "our"
                            | "this"
                            | "exposure"
                            | "shutter"
                            | "at"
                            | "and"
                            | "telephoto"
                            | "ultrawide"
                            | "macro"
                            | "smiling"
                            | "looking"
                            | "lens"
                            | "flash"
                    )
                    || (first_tok.starts_with("iso")
                        && first_tok[3..]
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_digit()))
                    || (first_tok.starts_with('f')
                        && first_tok[1..]
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_digit()))
                    || first_tok.starts_with("1/")
                    || first_tok
                        .chars()
                        .all(|c| c.is_ascii_digit() || c == '-' || c == '.');
                if looks_like_exif_or_non_cam {
                    continue;
                }
                return (
                    Some(cam.to_string()),
                    remove_span(text, start, after_offset + consumed),
                );
            }
        }
    }
    (None, text.to_string())
}

fn extract_tags(text: &str) -> (Vec<String>, String) {
    let mut current = text.to_string();
    let mut tags = Vec::new();

    for trigger in ["tagged", "tag"] {
        while let Some((start, end)) = find_word_phrase_ci(&current, trigger) {
            let after = current[end..].trim_start();
            let after_offset = current.len() - after.len();
            let (tag_str, consumed) = take_clause_tokens(after, 2, CLAUSE_STOP_BOUNDARIES);
            if tag_str.is_empty() {
                break;
            }
            tags.push(tag_str);
            current = remove_span(&current, start, after_offset + consumed);
        }
    }

    let mut cleaned_tokens = Vec::new();
    for tok in current.split_whitespace() {
        if let Some(rest) = tok.strip_prefix('#') {
            let tag = rest.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
            if !tag.is_empty() {
                tags.push(tag.to_string());
                continue;
            }
        }
        cleaned_tokens.push(tok);
    }

    (tags, cleaned_tokens.join(" "))
}

fn extract_kind(text: &str) -> (Option<AssetKind>, String) {
    let explicit_patterns: &[(&str, AssetKind)] = &[
        ("live photos", AssetKind::LivePhoto),
        ("live photo", AssetKind::LivePhoto),
        ("motion photos", AssetKind::MotionPhoto),
        ("motion photo", AssetKind::MotionPhoto),
        ("raw + jpg", AssetKind::RawJpgStack),
        ("raw+jpg", AssetKind::RawJpgStack),
        ("raw photos", AssetKind::RawJpgStack),
        ("raw files", AssetKind::RawJpgStack),
        ("only raw", AssetKind::RawJpgStack),
        ("raw", AssetKind::RawJpgStack),
        ("only videos", AssetKind::Video),
        ("videos", AssetKind::Video),
        ("video", AssetKind::Video),
        ("movies", AssetKind::Video),
        ("clips", AssetKind::Video),
        ("only show photos", AssetKind::Photo),
        ("only photos", AssetKind::Photo),
        ("photos only", AssetKind::Photo),
        ("still photos", AssetKind::Photo),
    ];

    for &(phrase, kind) in explicit_patterns {
        let (found, next) = strip_phrase_ci(text, phrase);
        if found {
            return (Some(kind), next);
        }
    }

    let mut cleaned = text.to_string();
    for generic in [
        "photos", "photo", "pictures", "picture", "pics", "images", "image",
    ] {
        let (found, next) = strip_phrase_ci(&cleaned, generic);
        if found {
            cleaned = next;
        }
    }
    (None, cleaned)
}

fn extract_favorite(text: &str) -> (Option<bool>, String) {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("fav") && !lower.contains("starred") {
        return (None, text.to_owned());
    }
    // Match the negative form first. Otherwise "not favorites" is parsed as
    // the opposite request and the remaining "not" becomes a visual subject.
    for phrase in [
        "not favorites",
        "not favourites",
        "not favorite",
        "not favourite",
        "not starred",
        "unstarred",
        "unfavorited",
        "unfavourited",
        "exclude favorites",
        "exclude favourites",
        "excluding favorites",
        "excluding favourites",
        "without favorites",
        "without favourites",
        "non-favorites",
        "non-favourites",
        "non-favorite",
        "non-favourite",
        "non favorites",
        "non favourites",
        "non favorite",
        "non favourite",
    ] {
        if let Some((start, end)) = find_word_phrase_ci(text, phrase) {
            return (Some(false), remove_span(text, start, end));
        }
    }
    for phrase in [
        "only favorites",
        "only favourites",
        "favorites only",
        "favourites only",
        "favorites",
        "favorite",
        "favourites",
        "favourite",
        "starred",
    ] {
        let (found, next) = strip_phrase_ci(text, phrase);
        if found {
            return (Some(true), next);
        }
    }
    (None, text.to_string())
}

fn clean_location_candidate(raw: &str) -> String {
    let mut parts: Vec<&str> = raw.split_whitespace().collect();
    while let Some(first) = parts.first() {
        if first.eq_ignore_ascii_case("the")
            || first.eq_ignore_ascii_case("my")
            || first.eq_ignore_ascii_case("our")
        {
            parts.remove(0);
        } else {
            break;
        }
    }
    while let Some(last) = parts.last() {
        if matches!(
            last.to_ascii_lowercase().as_str(),
            "trip"
                | "trips"
                | "vacation"
                | "visit"
                | "folder"
                | "album"
                | "event"
                | "pics"
                | "photos"
        ) {
            parts.pop();
        } else {
            break;
        }
    }
    parts.join(" ")
}

/// "In a green shirt" describes the subject. Check the whole phrase
/// so a place such as "Medicine Hat" can still pass through.
pub(super) fn describes_clothing(lower: &str) -> bool {
    const CLOTHES: &[&str] = &[
        "shirt", "t-shirt", "sweater", "hoodie", "jacket", "coat", "dress", "suit", "uniform",
        "costume", "hat", "helmet", "boots", "jeans", "glasses", "scarf", "outfit",
    ];
    const MODIFIERS: &[&str] = &[
        "a", "an", "the", "my", "his", "her", "their", "black", "white", "red", "orange", "yellow",
        "green", "blue", "purple", "pink", "brown", "gray", "grey", "dark", "light", "flight",
        "space", "wedding", "school", "military", "striped",
    ];
    let mut words = lower.split_whitespace();
    words
        .next_back()
        .is_some_and(|word| CLOTHES.contains(&word))
        && words.all(|word| MODIFIERS.contains(&word))
}

fn is_plausible_location(place: &str, known_folders: &[String]) -> bool {
    let low = place.trim().to_ascii_lowercase();
    // Connectors left between adjacent metadata filters are never places.
    // In particular "and" also occurs inside "Portland".
    if matches!(
        low.as_str(),
        "" | "and" | "or" | "but" | "with" | "of" | "at" | "in" | "from"
    ) {
        return false;
    }

    // Always allow if it matches a known folder name.
    if known_folders.iter().any(|f| {
        let clean = strip_folder_count(f).to_ascii_lowercase();
        has_word(&clean, &low)
    }) {
        return true;
    }

    if describes_clothing(&low) {
        return false;
    }

    const NON_LOC_WORDS: &[&str] = &[
        "the",
        "my",
        "all",
        "a",
        "an",
        "this",
        "that",
        "these",
        "those",
        "library",
        "folder",
        "album",
        "search",
        "sun",
        "sunlight",
        "shade",
        "shadow",
        "shadows",
        "dark",
        "darkness",
        "night",
        "sunset",
        "sunrise",
        "dawn",
        "dusk",
        "golden",
        "hour",
        "rain",
        "snow",
        "fog",
        "mist",
        "clouds",
        "sky",
        "water",
        "air",
        "flight",
        "motion",
        "action",
        "focus",
        "silhouette",
        "black",
        "white",
        "color",
        "colour",
        "monochrome",
        "sepia",
        "cage",
        "tree",
        "trees",
        "grass",
        "bed",
        "car",
        "window",
        "mirror",
        "hat",
        "dress",
        "suit",
        "red",
        "blue",
        "green",
        "yellow",
        "outdoor",
        "outdoors",
        "indoor",
        "indoors",
        "outside",
        "inside",
        "nature",
        "wild",
        "distance",
        "background",
        "foreground",
        "above",
        "below",
        "front",
        "back",
        "beach",
        "beaches",
        "mountain",
        "mountains",
        "forest",
        "woods",
        "lake",
        "river",
        "ocean",
        "sea",
        "park",
        "garden",
        "city",
        "street",
        "cafe",
        "restaurant",
        "kitchen",
        "pool",
        "wedding",
        "concert",
        "canyon",
        "desert",
        "island",
        "trail",
        "coast",
        "shore",
        "hills",
        "valley",
        "field",
        "meadow",
        "reeds",
        "backyard",
        "patio",
    ];

    // Reject if EVERY word (ignoring articles) is a visual/scene/style word.
    let words: Vec<String> = low
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return false;
    }
    if words.iter().all(|w| NON_LOC_WORDS.contains(&w.as_str())) {
        return false;
    }
    // Reject obvious visual idioms like "black and white", "a cage", "the sun".
    if matches!(
        low.as_str(),
        "black and white" | "black & white" | "golden hour" | "blue hour" | "a cage" | "a tree"
    ) {
        return false;
    }
    true
}

// The noun after a title belongs to the location clause. Leaving
// "folder" as its own semantic search loses every otherwise valid hit.
fn location_end(text: &str, end: usize) -> usize {
    let rest = text[end..].trim_start();
    if let Some((0, n)) = find_word_phrase_ci(rest, "folder") {
        text.len() - rest.len() + n
    } else {
        end
    }
}

fn extract_location(text: &str, known_folders: &[String]) -> (Option<String>, String) {
    // 1. Direct match against known library folder names (longest-first, count-stripped).
    let mut clean_folders: Vec<&str> = known_folders
        .iter()
        .map(|f| strip_folder_count(f))
        .filter(|f| !f.is_empty())
        .collect();
    clean_folders.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    for folder in &clean_folders {
        if let Some((start, end)) = find_word_phrase_ci(text, folder) {
            let span_start = strip_optional_leading_prep(text, start);
            return (
                Some((*folder).to_string()),
                remove_span(text, span_start, location_end(text, end)),
            );
        }
    }

    // 1b. Distinctive folder keyword match (e.g. "zoo" -> "Portland Zoo 6-21", "graduation"/"grad" -> "CS Grad Pics 2026").
    let lower_text = text.to_ascii_lowercase();
    for folder in &clean_folders {
        let f_low = folder.to_ascii_lowercase();
        for kw in [
            ("graduation", "grad"),
            ("grad", "grad"),
            ("zoo", "zoo"),
            ("waterfall", "falls"),
        ] {
            if has_word(&lower_text, kw.0) && f_low.contains(kw.1) {
                if let Some((s, e)) = find_word_phrase_ci(text, kw.0) {
                    let span_start = strip_optional_leading_prep(text, s);
                    return (
                        Some((*folder).to_string()),
                        remove_span(text, span_start, location_end(text, e)),
                    );
                }
            }
        }
    }

    // 2. Preposition-triggered locations ("in Kyoto", "from Tokyo", "at Multnomah Falls"),
    // guarded against visual/scene phrases like "cat in the sun" or "monkey in a cage".
    // An earlier "in" may describe the subject ("in uniform in Portland").
    let tokens = tokenize_with_spans(text);
    for trigger in ["in", "from", "at"] {
        for &(word, start, end) in &tokens {
            if !word.eq_ignore_ascii_case(trigger) {
                continue;
            }
            let after = text[end..].trim_start();
            let after_offset = text.len() - after.len();
            let (raw_place, consumed) = take_clause_tokens(after, 3, CLAUSE_STOP_BOUNDARIES);
            let place = clean_location_candidate(&raw_place);
            if is_plausible_location(&place, known_folders) {
                return (
                    Some(place),
                    remove_span(text, start, location_end(text, after_offset + consumed)),
                );
            }
        }
    }

    (None, text.to_string())
}

fn extract_semantic_query(text: &str) -> Option<String> {
    const STOP_WORDS: &[&str] = &[
        "show",
        "me",
        "find",
        "search",
        "for",
        "get",
        "give",
        "all",
        "my",
        "our",
        "the",
        "a",
        "an",
        "of",
        "only",
        "just",
        "with",
        "and",
        "or",
        "please",
        "some",
        "any",
        "from",
        "in",
        "at",
        "on",
        "that",
        "those",
        "these",
        "have",
        "has",
        "had",
        "are",
        "were",
        "was",
        "is",
        "instead",
        "about",
        "taken",
        "shot",
        "shots",
        "shoot",
        "did",
        "take",
        "took",
        "capture",
        "captured",
        "containing",
        "featuring",
        "during",
        "how",
        "many",
        "do",
        "i",
        "what",
        "which",
        "where",
        "when",
        "pull",
        "up",
        "look",
        "ones",
        "one",
        "trip",
        "trips",
        "now",
        "switch",
        "to",
        "too",
        "actually",
    ];

    let words: Vec<String> = text
        .split_whitespace()
        .filter_map(|raw| {
            let cleaned = raw.trim_matches(|c: char| {
                !c.is_alphanumeric() && c != '-' && c != '_' && c != '+' && c != '&' && c != '/'
            });
            if cleaned.is_empty() {
                return None;
            }
            let lower = cleaned.to_ascii_lowercase();
            if STOP_WORDS.contains(&lower.as_str()) {
                return None;
            }
            Some(cleaned.to_string())
        })
        .collect();

    if words.is_empty() {
        None
    } else {
        Some(words.join(" "))
    }
}

fn build_assistant_reply(plan: &RouterPlan) -> String {
    if !plan_has_any_criteria(plan) {
        if plan.clear_prior_filters {
            return "Cleared active search filters. What would you like to find?".to_string();
        }
        return "Tell me what photos or videos you are looking for.".to_string();
    }

    let mut parts = Vec::new();
    let noun = match plan.kind {
        Some(AssetKind::Video) => "videos",
        Some(AssetKind::LivePhoto) => "Live Photos",
        Some(AssetKind::MotionPhoto) => "Motion Photos",
        Some(AssetKind::RawJpgStack) => "RAW files",
        Some(AssetKind::Photo) => "photos",
        None => "items",
    };

    if plan.favorite == Some(true) {
        parts.push(format!("favorite {noun}"));
    } else {
        parts.push(noun.to_string());
    }

    if let Some(q) = &plan.semantic_query {
        parts.push(format!("matching \"{q}\""));
    }
    if let Some(ocr) = &plan.ocr_terms {
        parts.push(format!("with text \"{ocr}\""));
    }
    if !plan.person_names.is_empty() {
        let join = if plan.match_any_person {
            " or "
        } else {
            " and "
        };
        parts.push(format!("featuring {}", plan.person_names.join(join)));
    }
    if !plan.exclude_person_names.is_empty() {
        parts.push(format!("without {}", plan.exclude_person_names.join(", ")));
    }
    if plan.has_people == Some(false) {
        parts.push("without people".to_string());
    } else if plan.has_people == Some(true) && plan.person_names.is_empty() {
        parts.push("with people".to_string());
    }
    if let (Some(lo), Some(hi)) = (plan.min_faces, plan.max_faces) {
        if lo == hi {
            parts.push(format!("with {lo} face{}", if lo == 1 { "" } else { "s" }));
        } else {
            parts.push(format!("with {lo}-{hi} faces"));
        }
    } else if plan.max_faces == Some(1) {
        parts.push("solo".to_string());
    } else if let Some(lo) = plan.min_faces {
        parts.push(format!("with {lo}+ people"));
    }
    if let Some(loc) = &plan.location_query {
        parts.push(format!("in {loc}"));
    }
    if let Some(ex_loc) = &plan.exclude_location_query {
        parts.push(format!("not in {ex_loc}"));
    }
    if let Some(cam) = &plan.camera_model {
        parts.push(format!("shot on {cam}"));
    }
    if let Some(lens) = &plan.lens_model {
        parts.push(format!("with {lens}"));
    }
    if let Some(orient) = &plan.orientation {
        parts.push(format!("({orient})"));
    }
    if !plan.tags.is_empty() {
        parts.push(format!("tagged {}", plan.tags.join(", ")));
    }
    if plan.date_from_ms.is_some() || plan.date_to_ms.is_some() {
        parts.push("within the selected date range".to_string());
    }
    if let Some(sort) = &plan.sort_by {
        let label = match sort.as_str() {
            "best" => "sorted by top picks",
            "capture_desc" => "newest first",
            "capture_asc" => "oldest first",
            "iso_desc" => "highest ISO first",
            "iso_asc" => "lowest ISO first",
            "focal_asc" => "widest focal length first",
            "focal_desc" => "most zoomed first",
            "aperture_asc" => "widest aperture first",
            "shutter_asc" => "fastest shutter first",
            "shutter_desc" => "longest exposure first",
            "duration_desc" => "longest video first",
            _ => "",
        };
        if !label.is_empty() {
            parts.push(label.to_string());
        }
    }

    format!("Searching for {}.", parts.join(" "))
}

pub(super) fn build_suggestions(plan: &RouterPlan) -> Vec<String> {
    if !plan_has_any_criteria(plan) {
        return vec![
            "Favorites".to_string(),
            "Videos from last month".to_string(),
            "Photos from last summer".to_string(),
        ];
    }

    let mut suggestions = Vec::new();
    if plan.kind != Some(AssetKind::Video) {
        suggestions.push("Only videos".to_string());
    }
    if plan.favorite != Some(true) {
        suggestions.push("Favorites only".to_string());
    }
    suggestions.push("Start over".to_string());
    suggestions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::LibraryChatContext;

    fn test_input(msg: &str, prior: RouterPlan) -> ChatTurnInput {
        ChatTurnInput {
            user_message: msg.to_string(),
            prior_filters: prior,
            recent_turns: Vec::new(),
            known_person_names: vec!["Sebastian".to_string(), "AJ".to_string()],
            known_cameras: vec!["ILCE-7M4".to_string(), "iPhone 15 Pro".to_string()],
            known_lenses: vec!["FE 24-70mm F2.8 GM II".to_string()],
            library: LibraryChatContext {
                known_folders: vec![
                    "Portland Zoo 6-21 (146)".to_string(),
                    "CS Grad Pics 2026 (236)".to_string(),
                ],
                ..Default::default()
            },
            current_date_utc: Utc.with_ymd_and_hms(2026, 11, 22, 12, 0, 0).unwrap(),
            tz_offset_minutes: None,
        }
    }

    #[test]
    fn filter_controls_preserve_unrelated_exclusions_and_chosen_people() {
        let prior = RouterPlan {
            favorite: Some(false),
            person_names: vec!["Alex".into()],
            person_choices: [("alex".to_string(), "b".to_string())].into(),
            has_people: Some(true),
            exclude_person_names: vec!["Paris".into(), "Sebastian".into()],
            exclude_location_query: Some("Paris".into()),
            exclude_kind: Some(AssetKind::LivePhoto),
            tags: vec!["Filter Coffee".into(), "Can't include videos too".into()],
            date_from_ms: Some(1234),
            ..Default::default()
        };
        let remove = |label: &str| {
            let text = format!("Remove the {label} filter");
            let edit = filter_control(&text, &prior).expect("recognized control");
            assert_eq!(
                ClassicChatRouter::new().parse_turn(&test_input(&text, prior.clone())),
                edit
            );
            edit
        };
        let result = remove("Exclude Favorites");
        assert_eq!(result.favorite, None);
        assert_eq!(result.person_choices, prior.person_choices);
        assert_eq!(result.exclude_person_names, prior.exclude_person_names);
        assert_eq!(result.exclude_location_query, prior.exclude_location_query);
        assert_eq!(result.exclude_kind, prior.exclude_kind);
        let result = remove("Without: Paris");
        assert_eq!(result.exclude_person_names, ["Sebastian"]);
        assert_eq!(result.exclude_location_query, prior.exclude_location_query);
        let result = remove("Not in: Paris");
        assert_eq!(result.exclude_location_query, None);
        assert_eq!(result.exclude_person_names, prior.exclude_person_names);
        let result = remove("Exclude: Live Photo");
        assert_eq!(result.exclude_kind, None);
        assert_eq!(result.exclude_person_names, prior.exclude_person_names);
        assert_eq!(
            remove("Tag: Filter Coffee").tags,
            ["Can't include videos too"]
        );
        assert_eq!(
            remove("Tag: Can't include videos too").tags,
            ["Filter Coffee"]
        );
        assert_eq!(remove("From 1/1/1970").date_from_ms, None);
        let result = remove("People: Present");
        assert_eq!(result.has_people, None);
        assert_eq!(result.person_names, prior.person_names);
        assert_eq!(result.person_choices, prior.person_choices);
        let result = remove("Person: Alex");
        assert!(result.person_names.is_empty() && result.person_choices.is_empty());
        let cleared = filter_control("Clear filters", &prior).unwrap();
        assert!(!plan_has_any_criteria(&cleared));
        assert!(cleared.person_choices.is_empty());
        assert!(filter_control("Remove the mountains from my photo", &prior).is_none());
        assert!(filter_control("Remove the sunset filter", &prior).is_none());
    }

    #[test]
    fn people_match_full_names_first_and_keep_shared_first_names_for_the_picker() {
        let router = ClassicChatRouter::new();
        for (prompt, include, exclude) in [
            (
                "Find photos of Alex without Morgan",
                vec!["Alex"],
                vec!["Morgan Chu"],
            ),
            (
                "Find photos of Morgan without Alex",
                vec!["Morgan Chu"],
                vec!["Alex"],
            ),
            (
                "Show photos with Alex Lin except for Alex Robertson",
                vec!["Alex Lin"],
                vec!["Alex Robertson"],
            ),
            (
                "Find photos of Alex Robertson without Alex Lin",
                vec!["Alex Robertson"],
                vec!["Alex Lin"],
            ),
            (
                "Show photos of ÉLODIE without Morgan and Alex Lin",
                vec!["Élodie"],
                vec!["Morgan Chu", "Alex Lin"],
            ),
            (
                "Show photos with 李, Morgan and Élodie",
                vec!["李", "Morgan Chu", "Élodie"],
                vec![],
            ),
            (
                "Show pictures of Alex Lin, but not Morgan",
                vec!["Alex Lin"],
                vec!["Morgan Chu"],
            ),
            (
                "Show photos with 李，without Alex Robertson",
                vec!["李"],
                vec!["Alex Robertson"],
            ),
            ("Show photos of Alex   Lin", vec!["Alex Lin"], vec![]),
        ] {
            let mut input = test_input(prompt, RouterPlan::default());
            input.known_person_names = ["Alex Robertson", "Morgan Chu", "Alex Lin", "Élodie", "李"]
                .map(String::from)
                .into();
            for _ in 0..2 {
                assert!(is_filter_only_request(&input), "{prompt}");
                let plan = router.parse_turn(&input);
                assert_eq!(plan.person_names, include, "{prompt}");
                assert_eq!(plan.exclude_person_names, exclude, "{prompt}");
                assert_eq!(plan.semantic_query, None, "{prompt}");
                assert_eq!(plan.location_query, None, "{prompt}");
                input.known_person_names.reverse();
            }
        }
    }

    #[test]
    fn explicit_sign_text_does_not_require_inference_or_add_filters() {
        for (prompt, words) in [
            (r#"Find photos with the text "OPEN""#, "OPEN"),
            (
                "Find photos with the exact words Blue Harbor",
                "Blue Harbor",
            ),
            (
                "Find photos with the text “Morgan in 2024”",
                "Morgan in 2024",
            ),
            ("Show photos with the text ‘clear filters’", "clear filters"),
            ("Find photos with the text “what year”", "what year"),
        ] {
            let mut input = test_input(prompt, RouterPlan::default());
            input.known_person_names = vec!["Morgan".into(), "Blue Harbor".into()];
            assert!(is_filter_only_request(&input), "{prompt}");
            let plan = ClassicChatRouter::new().parse_turn(&input);
            assert_eq!(plan.ocr_terms.as_deref(), Some(words), "{prompt}: {plan:?}");
            assert!(plan.person_names.is_empty());
            assert!(plan.location_query.is_none() && plan.semantic_query.is_none());
            assert!(plan.date_from_ms.is_none() && plan.date_to_ms.is_none());
        }
        let signs = test_input(
            "Find beach signs with the text “OPEN”",
            RouterPlan::default(),
        );
        assert!(!is_filter_only_request(&signs));
        let plan = ClassicChatRouter::new().parse_turn(&signs);
        assert_eq!(plan.ocr_terms.as_deref(), Some("OPEN"));
        assert!(plan
            .semantic_query
            .as_deref()
            .is_some_and(|q| q.contains("beach")));
    }

    #[test]
    fn named_people_are_matched_at_word_boundaries_outside_ocr() {
        let mut input = test_input(
            "Show photos of Morganville with text saying \"without Chris\"",
            RouterPlan::default(),
        );
        input.known_person_names = vec!["Morgan".into(), "Chris".into()];
        assert!(!is_filter_only_request(&input));
        let plan = ClassicChatRouter::new().parse_turn(&input);
        assert!(plan.person_names.is_empty() && plan.exclude_person_names.is_empty());
        assert_eq!(plan.ocr_terms.as_deref(), Some("without Chris"));
        assert_eq!(plan.semantic_query.as_deref(), Some("Morganville"));
    }

    #[test]
    fn short_name_matching_scales_with_the_visible_people_list() {
        let mut input = test_input(
            "Show photos of Sam without Person14999",
            RouterPlan::default(),
        );
        input.known_person_names = (0..15_000).map(|i| format!("Person{i} Surname")).collect();
        input.known_person_names.push("Sam Lee".into());
        let plan = ClassicChatRouter::new().parse_turn(&input);
        assert_eq!(plan.person_names, ["Sam Lee"]);
        assert_eq!(plan.exclude_person_names, ["Person14999 Surname"]);
    }

    #[test]
    fn name_filters_recognize_decomposed_accents_and_keep_them_distinct() {
        let mut input = test_input(
            "Show photos of ĐU\u{031B}\u{0301}C without JOSE\u{0301}",
            RouterPlan::default(),
        );
        input.known_person_names = vec!["Đức Anh".into(), "José".into(), "Jose".into()];
        assert!(is_filter_only_request(&input));
        let plan = ClassicChatRouter::new().parse_turn(&input);
        assert_eq!(plan.person_names, ["Đức Anh"]);
        assert_eq!(plan.exclude_person_names, ["José"]);
        let mut generated = RouterPlan {
            person_names: vec!["ĐỨC ANH".into(), "Jose".into()],
            ..Default::default()
        };
        ground_people(
            &input.user_message,
            &input.known_person_names,
            &mut generated,
        );
        assert_eq!(generated.person_names, plan.person_names);
        assert_eq!(generated.exclude_person_names, plan.exclude_person_names);
        let next = RouterPlan {
            person_names: vec!["Jose\u{0301}".into()],
            ..Default::default()
        };
        let refined = merge_router_plan(&plan, &next);
        assert!(refined.exclude_person_names.is_empty());
        assert_eq!(refined.person_names.len(), 2);
    }

    #[test]
    fn favorite_filters_and_focal_lengths_are_literal_even_when_the_router_guesses() {
        for (prompt, expected) in [
            (
                "Show me my favorite photos from our beach trip last summer",
                Some(true),
            ),
            ("Show starred photos of a sunset", Some(true)),
            ("Find favourites with dogs", Some(true)),
            ("Find photos of a forest excluding favorites", Some(false)),
            ("Show photos of my favourite camera", None),
            ("Show photos tagged favorites", None),
            ("Look for signs with the exact words Favorite Place", None),
        ] {
            let mut plan = RouterPlan {
                intent: Some("search".into()),
                ..Default::default()
            };
            ground_filters(&test_input(prompt, RouterPlan::default()), &mut plan);
            assert_eq!(plan.favorite, expected, "{prompt}");
        }
        for prompt in [
            "Show photos that are not favorites",
            "Show non-favourite photos",
            "Find unstarred photos",
            "Exclude favorites",
        ] {
            let input = test_input(prompt, RouterPlan::default());
            let plan = ClassicChatRouter::new().parse_turn(&input);
            assert_eq!(plan.favorite, Some(false), "{prompt}: {plan:?}");
            assert_eq!(plan.semantic_query, None, "{prompt}");
        }
        let input = test_input(
            "Find portraits taken at 56mm and f/1.4",
            RouterPlan::default(),
        );
        for guessed in ["56mm", "56mm f/1.4"] {
            let mut plan = RouterPlan {
                intent: Some("search".into()),
                lens_model: Some(guessed.into()),
                ..Default::default()
            };
            ground_filters(&input, &mut plan);
            assert_eq!(plan.lens_model, None);
            assert_eq!(plan.focal_length_min_mm, Some(56.));
            assert_eq!(plan.aperture_min_f, Some(1.4));
        }
        let mut named = input;
        named.user_message = "Find portraits taken with my 56mm f/1.4 lens".into();
        named.known_lenses = vec!["56mm f/1.4".into()];
        let mut plan = RouterPlan {
            intent: Some("search".into()),
            ..Default::default()
        };
        ground_filters(&named, &mut plan);
        assert_eq!(plan.lens_model.as_deref(), Some("56mm f/1.4"));
    }

    #[test]
    fn fixed_values_survive_when_the_model_only_supplies_a_subject() {
        let route = |prompt: &str, subject: &str, place: Option<&str>| {
            let mut input = test_input(prompt, RouterPlan::default());
            input.known_cameras.push("X-T5".into());
            input.tz_offset_minutes = Some(330);
            let mut plan = RouterPlan {
                intent: Some("search".into()),
                location_query: place.map(str::to_owned),
                semantic_query: Some(subject.into()),
                ..Default::default()
            };
            ground_filters(&input, &mut plan);
            plan
        };
        let camera = route(
            "Find portraits taken with the X-T5 at 56mm and f/1.4",
            "portraits taken with X-T5 at 56mm and f/1.4",
            None,
        );
        assert_eq!(camera.camera_model.as_deref(), Some("X-T5"));
        assert_eq!(camera.focal_length_min_mm, Some(56.0));
        assert_eq!(camera.focal_length_max_mm, Some(56.0));
        assert_eq!(camera.aperture_min_f, Some(1.4));
        assert_eq!(camera.aperture_max_f, Some(1.4));
        assert_eq!(camera.semantic_query.as_deref(), Some("portraits"));

        let date = route(
            "Find videos of trails with moss covered logs in December 2025",
            "videos of trails with moss covered logs",
            Some("trails with moss covered logs"),
        );
        assert_eq!(date.location_query, None);
        assert_eq!(date.kind, Some(AssetKind::Video));
        assert_eq!(
            date.date_from_ms,
            Some(
                Utc.with_ymd_and_hms(2025, 11, 30, 18, 30, 0)
                    .unwrap()
                    .timestamp_millis()
            )
        );
        assert_eq!(
            date.date_to_ms,
            Some(
                Utc.with_ymd_and_hms(2025, 12, 31, 18, 30, 0)
                    .unwrap()
                    .timestamp_millis()
                    - 1
            )
        );
        assert_eq!(
            date.semantic_query.as_deref(),
            Some("trails moss covered logs")
        );
        let group = route(
            "Show night photos with at least three people from Portland in 2024",
            "night photos with at least three people in Portland in 2024",
            Some("Portland"),
        );
        assert_eq!((group.min_faces, group.max_faces), (Some(3), None));
        assert!(group.date_from_ms.is_some() && group.date_to_ms.is_some());
        assert_eq!(group.semantic_query.as_deref(), Some("night"));
        let text = route(
            "Look for signs with the exact words Blue Harbor",
            "signs with the text blue harbor",
            Some("Blue Harbor"),
        );
        assert_eq!(text.location_query, None);
        let place = route(
            "Signs in Blue Harbor with the exact words Blue Harbor",
            "signs",
            Some("Blue Harbor"),
        );
        assert_eq!(place.location_query.as_deref(), Some("Blue Harbor"));
        assert_eq!(text.ocr_terms.as_deref(), Some("Blue Harbor"));
        assert_eq!(text.semantic_query.as_deref(), Some("signs"));
        let sign = route(
            "Signs with the exact words \"three people in 2024\"",
            "signs",
            None,
        );
        assert!(sign.min_faces.is_none() && sign.date_from_ms.is_none());
        let uncertain = route("Kayaks between 2022 and 2024", "kayaks", None);
        assert!(uncertain.date_from_ms.is_none());
    }

    #[test]
    fn people_counts_and_orientation_work_as_refinements() {
        let router = ClassicChatRouter::new();
        for (prompt, bounds) in [
            ("Photos with two people", (Some(2), Some(2))),
            ("Photos with at least three people", (Some(3), None)),
            ("Show photos with exactly 5 faces", (Some(5), Some(5))),
            ("Photos with fewer than 4 faces", (None, Some(3))),
            ("Photos with 4+ people", (Some(4), None)),
            ("Photos with at most two faces", (None, Some(2))),
        ] {
            let input = test_input(prompt, RouterPlan::default());
            assert!(is_filter_only_request(&input), "{prompt}");
            let plan = router.parse_turn(&input);
            assert_eq!((plan.min_faces, plan.max_faces), bounds, "{prompt}");
            assert_eq!(plan.semantic_query, None, "{prompt}");
        }
        let input = test_input(
            "Only the vertical ones",
            RouterPlan {
                semantic_query: Some("kayaks".into()),
                location_query: Some("Seattle".into()),
                ..Default::default()
            },
        );
        assert!(is_filter_only_request(&input));
        let plan = router.parse_turn(&input);
        assert_eq!(plan.orientation.as_deref(), Some("portrait"));
        assert_eq!(plan.location_query.as_deref(), Some("Seattle"));
        assert_eq!(plan.semantic_query.as_deref(), Some("kayaks"));
    }

    #[test]
    fn exif_values_keep_their_decimal_and_character_boundaries() {
        for (prompt, value) in [
            ("0.5s", 0.5),
            ("1.5 sec", 1.5),
            ("0.25 seconds", 0.25),
            ("1/500s", 0.002),
        ] {
            let mut plan = RouterPlan::default();
            extract_exif_filters(prompt, &mut plan);
            assert_eq!(plan.shutter_speed_min_sec, Some(value), "{prompt}");
            assert_eq!(plan.shutter_speed_max_sec, Some(value), "{prompt}");
        }
        let mut plan = RouterPlan::default();
        let rest = extract_exif_filters("猫24-70mm", &mut plan);
        assert_eq!(rest, "猫");
        assert_eq!(plan.focal_length_min_mm, Some(24.0));
        assert_eq!(plan.focal_length_max_mm, Some(70.0));
        let rest = extract_exif_filters("月56mm", &mut RouterPlan::default());
        assert_eq!(rest, "月");
    }

    #[test]
    fn distinct_aperture_and_focal_length_sorts() {
        for (query, order) in [
            ("photos at the widest aperture", "aperture_asc"),
            ("photos with the widest lens", "focal_asc"),
            ("the widest angle", "focal_asc"),
        ] {
            assert_eq!(extract_sort_by(query).0.as_deref(), Some(order));
        }
    }

    #[test]
    fn direct_gear_and_place_filters_need_no_visual_description() {
        let router = ClassicChatRouter::new();
        let input = |prompt: &str| {
            let mut input = test_input(prompt, RouterPlan::default());
            input.known_cameras.push("X-T5".into());
            input
        };
        let direct = |prompt: &str| {
            let request = input(prompt);
            assert!(is_filter_only_request(&request), "not direct: {prompt}");
            let plan = router.parse_turn(&request);
            assert_eq!(plan.semantic_query, None, "{prompt}: {plan:?}");
            plan
        };
        let wide = direct("Show me wide-angle photos under 24mm");
        assert_eq!(
            (wide.focal_length_min_mm, wide.focal_length_max_mm),
            (None, Some(24.0))
        );
        let tele = direct("Show telephoto photos over 100mm");
        assert_eq!(
            (tele.focal_length_min_mm, tele.focal_length_max_mm),
            (Some(100.0), None)
        );
        let camera = direct("Find photos taken with the X-T5 at 56mm and f/1.4");
        assert_eq!(camera.camera_model.as_deref(), Some("X-T5"));
        assert_eq!(camera.focal_length_min_mm, Some(56.0));
        assert_eq!(camera.aperture_min_f, Some(1.4));
        assert_eq!(camera.location_query, None);
        assert_eq!(
            direct("Show photos taken at 56mm").focal_length_max_mm,
            Some(56.0)
        );
        assert_eq!(direct("Photos shot at f/1.4").aperture_max_f, Some(1.4));
        assert_eq!(direct("Photos at ISO 400").iso_min, Some(400));
        let shutter = direct("Show photos taken with a 0.5s exposure");
        assert_eq!(shutter.shutter_speed_min_sec, Some(0.5));
        assert!(shutter.camera_model.is_none());
        let city = direct("Find photos of Sebastian in Portland without AJ");
        assert_eq!(city.location_query.as_deref(), Some("Portland"));
        assert_eq!(city.person_names, ["Sebastian"]);
        assert_eq!(city.exclude_person_names, ["AJ"]);
        assert_eq!(
            direct("Show shots in San Francisco")
                .location_query
                .as_deref(),
            Some("San Francisco")
        );
        for p in [
            "Find photos in the Hawaii Trip folder",
            "Find photos from my Hawaii Trip",
            "Show photos in our Hawaii folder",
        ] {
            assert_eq!(direct(p).location_query.as_deref(), Some("Hawaii"));
        }
        let mut known = input("Find photos in the Hawaii Trip folder");
        known.library.known_folders = vec!["Hawaii Trip (12)".into()];
        assert!(is_filter_only_request(&known));
        let found = router.parse_turn(&known);
        assert_eq!(found.location_query.as_deref(), Some("Hawaii Trip"));
        assert_eq!(found.semantic_query, None);
        let beach = router.parse_turn(&input(
            "Show me my favorite photos from our beach trip last summer",
        ));
        assert_eq!(beach.semantic_query.as_deref(), Some("beach"));
        assert_eq!(beach.location_query, None);
        let camera = router.parse_turn(&input("Photos taken with 富士フイルム"));
        assert_eq!(camera.camera_model.as_deref(), Some("富士フイルム"));
        let scene = router.parse_turn(&input("Find photos of blue herons in the reeds at sunset"));
        assert_eq!(scene.location_query, None);
        assert!(scene.semantic_query.unwrap().contains("reeds"));
        for prompt in [
            "Show wide-angle photos over 100mm",
            "Show wide-angle photos of a lake under 24mm",
            "Show photos of the northern lights in Portland",
            "Show photos from two weeks in Japan",
            "Photos in the rain",
            "Photos in my library",
            "Find portraits taken with the X-T5 at 56mm and f/1.4",
            "Show videos with 5s exposure",
            "Show photos in the mountains",
            "Show pictures at ISO 400 or 800",
            "Find photos taken with the X-T5 at blue hour",
            "Show photos from a trip to New York",
        ] {
            assert!(!is_filter_only_request(&input(prompt)), "{prompt}");
        }
    }

    #[test]
    fn alternatives_do_not_require_every_person_in_one_photo() {
        let router = ClassicChatRouter::new();
        let make = |prompt| router.parse_turn(&test_input(prompt, RouterPlan::default()));
        let either = make("Show photos of Sebastian or AJ");
        assert!(either.match_any_person);
        assert!(either.assistant_reply.contains("Sebastian or AJ"));
        let favorites = router.parse_turn(&test_input("Only favorites", either.clone()));
        assert!(favorites.match_any_person);
        let first = filter_control("Remove the Or person: AJ filter", &favorites).unwrap();
        assert_eq!(first.person_names, ["Sebastian"]);
        assert!(!first.match_any_person && first.favorite == Some(true));
        assert!(!make("Show photos of Sebastian and AJ").match_any_person);
        let neither = make("Show photos without Sebastian or AJ");
        assert!(!neither.match_any_person);
        assert_eq!(neither.exclude_person_names, ["Sebastian", "AJ"]);
        let mixed = make("Show photos of Sebastian, but not AJ");
        assert_eq!(mixed.person_names, ["Sebastian"]);
        assert_eq!(mixed.exclude_person_names, ["AJ"]);
        assert_eq!(mixed.semantic_query, None);
        for prompt in [
            "Show pictures of Sebastian and no one else",
            "Show pictures of Sebastian and nobody else",
        ] {
            let alone = make(prompt);
            assert_eq!(alone.max_faces, Some(1), "{prompt}");
            assert_ne!(alone.has_people, Some(false));
            assert_eq!(alone.semantic_query, None);
        }
        let one = make("Show pictures featuring exactly one person");
        assert_eq!((one.min_faces, one.max_faces), (Some(1), Some(1)));
        assert_eq!(one.semantic_query, None);
    }

    #[test]
    fn direct_filters_are_narrow_and_keep_date_refinements() {
        let router = ClassicChatRouter::new();
        for prompt in [
            "Show my photos from the last two weeks",
            "Show me last year’s pictures",
            "Last year's photos",
            "Only show favorites",
            "Favorites only",
            "Find my most recent photos",
            "Show my newest still photos",
            "Show my favorites",
            "Show my favorites from 2023",
            "Show me videos",
            "Only show photos",
            "Show videos from yesterday",
            "Show photos in December 2025",
            "Find photos from 2024",
            "Only show favorites with Sebastian",
            "Find photos of Sebastian without AJ",
            "Show videos with AJ and Sebastian",
            "Show photos of Sebastian or AJ",
            "Show photos without Sebastian",
        ] {
            let input = test_input(prompt, RouterPlan::default());
            assert!(is_filter_only_request(&input), "{prompt}");
            let plan = router.parse_turn(&input);
            assert!(plan_has_any_criteria(&plan), "{prompt}");
            assert_eq!(plan.semantic_query, None, "{prompt}");
            assert_eq!(plan.location_query, None, "{prompt}");
        }
        for prompt in [
            "Show my newest photos of the lake",
            "Who is in my favorites?",
            "Only show favorites with somebody",
            "Show photos of Sebastian and AJ or Morgan",
            "Show night photos with AJ",
            "How many photos?",
            "Last 5 pictures",
            "Photos from two weeks in Japan",
            "My favorite camera",
            "Find photos with text saying favorites",
            "Without videos",
            "What is my latest trip?",
        ] {
            assert!(
                !is_filter_only_request(&test_input(prompt, RouterPlan::default())),
                "{prompt}"
            );
        }
        let period = router.parse_turn(&test_input(
            "Show my photos from the last two weeks",
            RouterPlan::default(),
        ));
        let favorites = router.parse_turn(&test_input("Only show favorites", period.clone()));
        assert_eq!(favorites.favorite, Some(true));
        assert_eq!(favorites.date_from_ms, period.date_from_ms);
        assert_eq!(favorites.date_to_ms, period.date_to_ms);
        let new_topic = router.parse_turn(&test_input("Show my newest photos", favorites));
        assert_eq!(new_topic.favorite, None);
        assert_eq!(new_topic.date_from_ms, None);
        assert_eq!(new_topic.date_to_ms, None);
        assert_eq!(new_topic.sort_by.as_deref(), Some("capture_desc"));
    }

    #[test]
    fn word_durations_do_not_become_location_or_semantic_queries() {
        let router = ClassicChatRouter::new();
        let parse = |text| router.parse_turn(&test_input(text, RouterPlan::default()));
        for (words, numbers) in [
            (
                "Show my photos from the last two weeks",
                "Show my photos from the last 2 weeks",
            ),
            ("Photos in the past THREE days", "Photos in the past 3 days"),
            ("Photos older than four years", "Photos older than 4 years"),
            ("Photos five months ago", "Photos 5 months ago"),
        ] {
            let actual = parse(words);
            let expected = parse(numbers);
            assert!(
                actual.date_from_ms.is_some() || actual.date_to_ms.is_some(),
                "{words}"
            );
            assert_eq!(actual.date_from_ms, expected.date_from_ms);
            assert_eq!(actual.date_to_ms, expected.date_to_ms);
            assert_eq!(actual.location_query, None, "{words}");
            assert_eq!(actual.semantic_query, None, "{words}");
        }
        let scoped = parse("Show me cats in the past two days");
        assert_eq!(scoped.semantic_query.as_deref(), Some("cats"));
        assert!(scoped.date_from_ms.is_some());
    }

    #[test]
    fn clothing_stays_with_the_subject_even_before_a_real_location() {
        let parse = |query: &str| {
            ClassicChatRouter::new().parse_turn(&test_input(query, RouterPlan::default()))
        };
        for (subject, word) in [
            ("a smiling pilot in uniform", "uniform"),
            ("a runner in a green shirt", "shirt"),
            ("a dog in a blue coat", "coat"),
            ("an astronaut in a helmet", "helmet"),
            ("an astronaut in a flight suit", "suit"),
        ] {
            for suffix in ["", " in Portland"] {
                let prompt = format!("Find photos of {subject}{suffix}");
                let plan = parse(&prompt);
                assert_eq!(
                    plan.location_query.as_deref(),
                    (!suffix.is_empty()).then_some("Portland"),
                    "{prompt}"
                );
                assert!(
                    plan.semantic_query
                        .as_deref()
                        .is_some_and(|s| s.contains(word) && !s.contains("Portland")),
                    "{prompt}: {plan:?}"
                );
            }
        }
        assert_eq!(
            parse("Find photos in Jersey City")
                .location_query
                .as_deref(),
            Some("Jersey City")
        );
        assert_eq!(
            parse("Find photos in Medicine Hat")
                .location_query
                .as_deref(),
            Some("Medicine Hat")
        );
        let mut input = test_input("Find photos in the Blue Coat folder", RouterPlan::default());
        input.library.known_folders.push("Blue Coat (32)".into());
        assert_eq!(
            ClassicChatRouter::new()
                .parse_turn(&input)
                .location_query
                .as_deref(),
            Some("Blue Coat")
        );
    }

    #[test]
    fn classic_handles_exif_orientation_negations_and_folders() {
        let router = ClassicChatRouter::new();

        // Preposition false-positive guard: "cat in the sun" must NOT set location_query="sun"!
        let cat = router.parse_turn(&test_input("cat in the sun", RouterPlan::default()));
        assert_eq!(cat.location_query, None);
        assert_eq!(cat.semantic_query.as_deref(), Some("cat sun"));

        // EXIF: focal + aperture + ISO + shutter
        let exif = router.parse_turn(&test_input(
            "ultrawide wide open grainy shots",
            RouterPlan::default(),
        ));
        assert_eq!(exif.focal_length_max_mm, Some(20.0));
        assert_eq!(exif.aperture_max_f, Some(2.0));
        assert_eq!(exif.iso_min, Some(3200));

        // Shutter + sort
        let sh = router.parse_turn(&test_input(
            "photos at 1/1000s or faster",
            RouterPlan::default(),
        ));
        assert!(sh.shutter_speed_max_sec.is_some());
        assert_eq!(sh.location_query, None);

        // Negations & face counts
        let neg = router.parse_turn(&test_input(
            "solo photos of Sebastian without AJ no videos",
            RouterPlan::default(),
        ));
        assert_eq!(neg.person_names, vec!["Sebastian".to_string()]);
        assert_eq!(neg.exclude_person_names, vec!["AJ".to_string()]);
        assert_eq!(neg.max_faces, Some(1));
        assert_eq!(neg.exclude_kind, Some(AssetKind::Video));

        // Known folder + gear matching
        let folder = router.parse_turn(&test_input(
            "graduation photos ILCE-7M4",
            RouterPlan::default(),
        ));
        assert_eq!(folder.location_query.as_deref(), Some("CS Grad Pics 2026"));
        assert_eq!(folder.camera_model.as_deref(), Some("ILCE-7M4"));

        // Filtered count stays search; broad meta goes to answer.
        let count = router.parse_turn(&test_input(
            "how many photos of Sebastian",
            RouterPlan::default(),
        ));
        assert_ne!(count.intent.as_deref(), Some("answer"));
        assert_eq!(count.person_names, vec!["Sebastian".to_string()]);

        let meta = router.parse_turn(&test_input("what cameras do I use?", RouterPlan::default()));
        assert_eq!(meta.intent.as_deref(), Some("answer"));
    }
}
