//! Keep literal filter values when a small model only returns the subject.
//! Run before merging the previous turn, so a user can refine a search.
use super::{
    extract_date_range, extract_exif_filters, extract_favorite, extract_kind, extract_known_camera,
    extract_known_lens, extract_ocr, extract_orientation, extract_semantic_query, numbered_faces,
    parse_year_token, strip_phrase_ci, strip_semantic_filler, tokenize_with_spans, ChatTurnInput,
    StripSuffixWord,
};
use crate::chat::schema::shift_plan_dates_to_utc;
use truongphoto_core::{AssetKind, RouterPlan};

/// Strong calendar cues only. A number printed on a sign, an ISO setting
/// or a folder title should not become a calendar restriction.
pub(super) fn has_calendar_date(text: &str) -> bool {
    let mut years = tokenize_with_spans(text)
        .into_iter()
        .filter(|(word, _, _)| {
            parse_year_token(word).is_some()
                || (word.len() == 10
                    && word
                        .split('-')
                        .next()
                        .is_some_and(|s| parse_year_token(s).is_some())
                    && word.matches('-').count() == 2)
        });
    let Some((word, start, _)) = years.next() else {
        return false;
    };
    if years.next().is_some() {
        return false;
    }
    let prefix = text[..start].trim_end();
    let lead = prefix.split_whitespace().next_back().unwrap_or_default();
    word.contains('-')
        || super::parse_month_name(lead).is_some()
        || ["in", "on", "during", "from"]
            .iter()
            .any(|p| prefix.strip_suffix_ci_word(p).is_some())
}

fn ground_camera(text: &str, input: &ChatTurnInput, plan: &mut RouterPlan) {
    let (lens, rest) = extract_known_lens(text, &input.known_lenses);
    let (camera, rest) = extract_known_camera(&rest, &input.known_cameras);
    // "At 56mm and f/1.4" describes two settings. Searching the lens
    // name for "56mm f/1.4" as well silently excludes zoom lenses.
    if lens.is_none()
        && !super::has_word(&text.to_ascii_lowercase(), "lens")
        && (plan.clear_prior_filters || plan.lens_model != input.prior_filters.lens_model)
        && plan.lens_model.as_deref().is_some_and(|model| {
            let model = model.to_ascii_lowercase();
            model.contains("mm")
                && model.split_whitespace().all(|word| {
                    let value = word
                        .strip_suffix("mm")
                        .or_else(|| word.strip_prefix("f/"))
                        .or_else(|| word.strip_prefix('f'));
                    value.is_some_and(|v| v.parse::<f64>().is_ok())
                })
        })
    {
        plan.lens_model = None;
    }
    if lens.is_some() {
        plan.lens_model = lens;
    }
    if camera.is_some() {
        plan.camera_model = camera;
    }

    // Use the same numeric parser as Basic, after removing complete lens
    // names. A zoom lens name isn't a request to filter the focal length.
    let lower = rest.to_ascii_lowercase();
    if !lower.bytes().any(|c| c.is_ascii_digit()) {
        return;
    }
    let mut exact = RouterPlan::default();
    extract_exif_filters(&rest, &mut exact);
    if lower.contains("mm")
        && (exact.focal_length_min_mm.is_some() || exact.focal_length_max_mm.is_some())
    {
        plan.focal_length_min_mm = exact.focal_length_min_mm;
        plan.focal_length_max_mm = exact.focal_length_max_mm;
    }
    if lower.contains("f/") && (exact.aperture_min_f.is_some() || exact.aperture_max_f.is_some()) {
        plan.aperture_min_f = exact.aperture_min_f;
        plan.aperture_max_f = exact.aperture_max_f;
    }
    if lower.contains("iso") && (exact.iso_min.is_some() || exact.iso_max.is_some()) {
        plan.iso_min = exact.iso_min;
        plan.iso_max = exact.iso_max;
    }
    if (lower.contains("shutter") || lower.contains("1/") || super::seconds_span(&lower).is_some())
        && (exact.shutter_speed_min_sec.is_some() || exact.shutter_speed_max_sec.is_some())
        && plan.kind != Some(AssetKind::Video)
    {
        plan.shutter_speed_min_sec = exact.shutter_speed_min_sec;
        plan.shutter_speed_max_sec = exact.shutter_speed_max_sec;
    }
}

/// "Signs with the exact words Blue Harbor" is a text search, even if the
/// model wrote Blue Harbor into both fields. Preserve an explicit place,
/// a known folder and inherited places.
fn copied_location(text: &str, input: &ChatTurnInput, plan: &RouterPlan) -> bool {
    let Some(place) = plan
        .location_query
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return false;
    };
    if (!plan.clear_prior_filters && input.prior_filters.location_query == plan.location_query)
        || input
            .library
            .known_folders
            .iter()
            .any(|f| super::strip_folder_count(f).eq_ignore_ascii_case(place))
        || [
            "in", "from", "at", "near", "around", "by", "outside", "inside",
        ]
        .iter()
        .any(|p| super::find_word_phrase_ci(text, &format!("{p} {place}")).is_some())
    {
        return false;
    }
    let key = truongphoto_core::person_lookup_key(place);
    let same = |s: &String| truongphoto_core::person_lookup_key(s) == key;
    plan.ocr_terms.as_ref().is_some_and(same)
        || plan
            .person_names
            .iter()
            .chain(&plan.exclude_person_names)
            .any(same)
        || (key.contains(" with ")
            && plan
                .semantic_query
                .as_deref()
                .is_some_and(|s| super::find_word_phrase_ci(s, place).is_some()))
}

fn strip_equipment(mut text: String, plan: &RouterPlan) -> String {
    for item in [plan.camera_model.as_ref(), plan.lens_model.as_ref()]
        .into_iter()
        .flatten()
    {
        text = strip_phrase_ci(&text, item).1;
    }
    if text.bytes().any(|c| c.is_ascii_digit()) {
        let mut repeated = RouterPlan::default();
        let clean = extract_exif_filters(&text, &mut repeated);
        // Strip only settings that are also being applied to the results.
        if [
            (repeated.focal_length_min_mm, plan.focal_length_min_mm),
            (repeated.focal_length_max_mm, plan.focal_length_max_mm),
            (repeated.aperture_min_f, plan.aperture_min_f),
            (repeated.aperture_max_f, plan.aperture_max_f),
            (repeated.shutter_speed_min_sec, plan.shutter_speed_min_sec),
            (repeated.shutter_speed_max_sec, plan.shutter_speed_max_sec),
        ]
        .iter()
        .all(|(a, b)| a.is_none() || a == b)
            && (repeated.iso_min.is_none() || repeated.iso_min == plan.iso_min)
            && (repeated.iso_max.is_none() || repeated.iso_max == plan.iso_max)
        {
            return clean;
        }
    }
    text
}

pub(in crate::chat) fn ground_filters(input: &ChatTurnInput, plan: &mut RouterPlan) {
    if plan.intent.as_deref() != Some("search") {
        return;
    }
    let (ocr, text) = extract_ocr(input.user_message.trim());
    let lower = text.to_ascii_lowercase();
    if ["remove ", "clear ", "reset ", "drop "]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return;
    }
    if ocr.is_some() {
        plan.ocr_terms = ocr;
    }
    let unambiguous = ![
        "before ",
        "after ",
        "between ",
        "until ",
        "since ",
        "except ",
        "not ",
        "excluding ",
        "without ",
        " or ",
        "\"",
        "“",
        "‘",
    ]
    .iter()
    .any(|p| lower.contains(p));
    // Preserve an explicit star constraint even when the model only
    // returns the date or scene. Quoted text and tag labels are literal.
    let star = if !lower.contains(['#', '"', '“', '‘'])
        && ![
            "tag ",
            "tagged ",
            "favorite camera",
            "favourite camera",
            "favorite lens",
            "favourite lens",
            "favorite place",
            "favourite place",
            "favorite person",
            "favourite person",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        extract_favorite(&text).0
    } else {
        None
    };
    if star.is_some() {
        plan.favorite = star;
    }
    let mut clean = copied_location(&text, input, plan);
    if clean {
        plan.location_query = None;
    }
    let mut equipment = false;
    if unambiguous {
        let (kind, _) = extract_kind(&text);
        if kind == Some(AssetKind::Video)
            && !lower.contains("no video")
            && !lower.contains(" and photos")
            && !lower.contains("photos and")
        {
            plan.kind = kind;
            clean = true;
        }
        if has_calendar_date(&lower) {
            let (date, _) = extract_date_range(
                &text,
                input.current_date_utc,
                &input.known_person_names,
                &input.library.known_folders,
            );
            if let Some((from, to)) = date {
                plan.date_from_ms = from;
                plan.date_to_ms = to;
                shift_plan_dates_to_utc(plan, input.tz_offset_minutes);
                clean = true;
            }
        }
        if let Some((min, max, _)) = numbered_faces(&text) {
            plan.min_faces = min;
            plan.max_faces = max;
            if plan.has_people == Some(false) {
                plan.has_people = None;
            }
            clean = true;
        }
        if let Some(orientation) = extract_orientation(&text)
            .0
            .filter(|o| o != "square" || lower.contains("square photo") || lower.contains("1:1"))
        {
            plan.orientation = Some(orientation);
            clean = true;
        }
        if text.bytes().any(|c| c.is_ascii_digit())
            || lower.contains("camera")
            || lower.contains("lens")
        {
            ground_camera(&text, input, plan);
            equipment = plan.camera_model.is_some()
                || plan.lens_model.is_some()
                || plan.focal_length_min_mm.is_some()
                || plan.focal_length_max_mm.is_some()
                || plan.aperture_min_f.is_some()
                || plan.aperture_max_f.is_some()
                || plan.shutter_speed_min_sec.is_some()
                || plan.shutter_speed_max_sec.is_some()
                || plan.iso_min.is_some()
                || plan.iso_max.is_some();
        }
    }
    if !clean && !equipment && star.is_none() && plan.ocr_terms.is_none() {
        return;
    }
    // Remove metadata echoes from the embedding query. Keep actual subjects
    // such as "night" or "trails with moss covered logs".
    if let Some(mut subject) = plan.semantic_query.take() {
        if let Some(ocr) = &plan.ocr_terms {
            let (terms, rest) = extract_ocr(&subject);
            subject = if terms.is_some() {
                rest
            } else {
                strip_phrase_ci(&subject, ocr).1
            };
        }
        if star.is_some() {
            subject = extract_favorite(&subject).1;
        }
        if equipment {
            subject = strip_equipment(subject, plan);
        }
        if plan.date_from_ms.is_some() && has_calendar_date(&subject) {
            subject = extract_date_range(
                &subject,
                input.current_date_utc,
                &input.known_person_names,
                &input.library.known_folders,
            )
            .1;
        }
        if plan.min_faces.is_some() || plan.max_faces.is_some() {
            if let Some((_, _, rest)) = numbered_faces(&subject) {
                subject = rest;
            }
        }
        if let Some(place) = &plan.location_query {
            subject = strip_phrase_ci(&subject, place).1;
        }
        if plan.orientation.is_some() {
            subject = extract_orientation(&subject).1;
        }
        let (kind, rest) = extract_kind(&subject);
        if kind == plan.kind || kind.is_none() {
            subject = rest;
        }
        plan.semantic_query =
            extract_semantic_query(&subject).and_then(|s| strip_semantic_filler(&s));
    }
}
