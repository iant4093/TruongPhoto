//! Resolve only names present in the message. Index the short message, not
//! the entire People list. An ambiguous first name stays short so the server
//! can offer the same identity picker for including and excluding someone.
use super::{extract_ocr, extract_semantic_query, StripSuffixWord};
use std::collections::{HashMap, HashSet};
use truongphoto_core::{person_lookup_key, RouterPlan};

#[derive(Default)]
pub(super) struct People {
    pub(super) included: Vec<String>,
    descriptions: Vec<String>,
    pub(super) any: bool,
    pub(super) excluded: Vec<String>,
    pub(super) rest: String,
    pub(super) all_explicit: bool,
}

struct Word {
    key: String,
    start: usize,
    end: usize,
}

fn trim_word(s: &str) -> &str {
    // A trailing combining mark can carry an accent. Keep it until NFC
    // normalization, trimming only spaces and surrounding punctuation.
    s.trim_matches(|c: char| {
        c.is_whitespace()
            || (c.is_ascii_punctuation() && !matches!(c, '-' | '_'))
            || matches!(
                c,
                '“' | '”' | '‘' | '’' | '，' | '、' | '。' | '！' | '？' | '…'
            )
    })
}

fn words(text: &str) -> Vec<Word> {
    let mut pos = 0;
    text.split_inclusive(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '&' | '，' | '、'))
        .filter_map(|piece| {
            let base = pos;
            pos += piece.len();
            let word = trim_word(piece);
            if word.is_empty() {
                return None;
            }
            let start = base + piece.find(word)?;
            Some(Word {
                key: person_lookup_key(word),
                start,
                end: start + word.len(),
            })
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Hit<'a> {
    last: usize,
    label: &'a str,
    exact: bool,
    from_library: bool,
}

fn find_names<'a>(
    text: &'a str,
    tokens: &[Word],
    known: &'a [String],
    proposed: &[&'a str],
) -> Vec<Option<Hit<'a>>> {
    let mut starts: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, word) in tokens.iter().enumerate() {
        starts.entry(&word.key).or_default().push(i);
    }
    let mut hits: Vec<Option<Hit<'a>>> = vec![None; tokens.len()];
    for (name, from_library) in known
        .iter()
        .map(|p| (p.as_str(), true))
        .chain(proposed.iter().map(|p| (*p, false)))
    {
        let name = name.trim();
        let mut parts = name.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let key = person_lookup_key(trim_word(first));
        let Some(positions) = starts.get(key.as_str()) else {
            continue;
        };
        for &i in positions {
            let mut last = i;
            let exact = parts.clone().all(|part| {
                let Some(next) = tokens.get(last + 1) else {
                    return false;
                };
                if !text[tokens[last].end..next.start].trim().is_empty()
                    || next.key != person_lookup_key(trim_word(part))
                {
                    return false;
                }
                last += 1;
                true
            });
            if exact {
                // Prefer a full name over any nickname. A model suggestion
                // cannot override a known identity, including a shared alias.
                if hits[i].is_none_or(|old| from_library && (!old.exact || last > old.last)) {
                    hits[i] = Some(Hit {
                        last,
                        label: name,
                        exact: true,
                        from_library,
                    });
                }
            } else if from_library && (first.len() > 1 || !first.is_ascii()) {
                match hits[i] {
                    None => {
                        hits[i] = Some(Hit {
                            last: i,
                            label: name,
                            exact: false,
                            from_library,
                        })
                    }
                    Some(hit)
                        if !hit.exact
                            && person_lookup_key(hit.label) != person_lookup_key(name) =>
                    {
                        hits[i] = Some(Hit {
                            label: &text[tokens[i].start..tokens[i].end],
                            ..hit
                        });
                    }
                    _ => {}
                }
            }
        }
    }
    hits
}

const NEGATIVE: &[&str] = &[
    "but not with",
    "but without",
    "but not",
    "not with",
    "except for",
    "without",
    "except",
    "excluding",
    "not",
    "no",
];
const POSITIVE: &[&str] = &[
    "of either",
    "with either",
    "either",
    "featuring",
    "with",
    "of",
    "by",
];

/// A small router can label the noun in "a smiling pilot" as a name.
/// Only reinterpret a lowercase description after an indefinite article.
/// In particular, "a photo of alex" and "a picture with sam" name people.
fn indefinite_subject(prefix: &str, typed: &str) -> bool {
    if !typed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b == b'-' || b == b' ')
    {
        return false;
    }
    let mut words = prefix.split_whitespace().rev();
    let article = words.by_ref().take(3).find(|word| {
        !matches!(
            *word,
            "smiling"
                | "laughing"
                | "young"
                | "old"
                | "happy"
                | "little"
                | "small"
                | "tall"
                | "running"
        )
    });
    matches!(article, Some("a" | "an"))
        && !matches!(
            words.next(),
            Some("without" | "except" | "excluding" | "not")
        )
}

pub(super) fn extract(text: &str, known: &[String], model: Option<&RouterPlan>) -> People {
    let mut result = People {
        all_explicit: true,
        ..People::default()
    };
    let proposed = model
        .map(|p| {
            p.person_names
                .iter()
                .chain(&p.exclude_person_names)
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if known.is_empty() && proposed.is_empty() {
        result.rest = text.to_string();
        return result;
    }
    let tokens = words(text);
    let hits = find_names(text, &tokens, known, &proposed);
    let mut cursor = 0;
    let mut previous = None;
    let mut conjunction = false;
    let mut seen = HashSet::new();
    for (word, hit) in tokens.iter().zip(hits) {
        let Some(hit) = hit else {
            continue;
        };
        if word.start < cursor {
            continue;
        }
        let end = tokens[hit.last].end;
        let prefix = text[cursor..word.start].trim_end();
        let connector = prefix
            .trim()
            .trim_matches([',', '，', '、'])
            .trim()
            .to_ascii_lowercase();
        let list = !prefix.is_empty() && matches!(connector.as_str(), "" | "and" | "or" | "&");
        let mut before = prefix;
        let mut explicit = true;
        let mut excluded = if let Some(rest) =
            NEGATIVE.iter().find_map(|p| prefix.strip_suffix_ci_word(p))
        {
            before = rest;
            true
        } else if let Some(rest) = POSITIVE.iter().find_map(|p| prefix.strip_suffix_ci_word(p)) {
            before = rest;
            false
        } else if let Some(neg) = previous.filter(|_| list) {
            before = "";
            neg
        } else {
            explicit = false;
            false
        };
        // A location or topic can also be a name. In model mode do not add
        // a positive filter for an incidental token the model didn't request.
        if let Some(plan) = model {
            let typed = person_lookup_key(&text[word.start..end]);
            let label = person_lookup_key(hit.label);
            let requested = |p: &String| {
                let p = person_lookup_key(p);
                p == label || p == typed || p.split_whitespace().next() == Some(word.key.as_str())
            };
            let negative = plan.exclude_person_names.iter().any(requested);
            if !excluded && !negative && !plan.person_names.iter().any(requested) {
                continue;
            }
            if !hit.from_library
                && !excluded
                && !negative
                && indefinite_subject(&connector, &text[word.start..end])
            {
                result.descriptions.push(text[word.start..end].to_owned());
                continue;
            }
            if !explicit && negative {
                excluded = true;
            }
        }
        result.all_explicit &= explicit;
        if seen.insert(person_lookup_key(hit.label)) {
            let names = if excluded {
                &mut result.excluded
            } else {
                &mut result.included
            };
            if !excluded && !names.is_empty() {
                // Only a connector between two positive names changes the
                // search. "Without Alex or Sam" still excludes both people.
                result.any |= previous == Some(false) && connector == "or";
                conjunction |= matches!(connector.as_str(), "and" | "&");
            }
            names.push(hit.label.to_string());
        }
        // Punctuation between the names belongs to the list. Otherwise
        // "Alex, but not Chris" leaves a comma as a visual search term.
        if previous.is_some()
            && explicit
            && before.trim().trim_matches([',', '，', '、']).is_empty()
        {
            before = "";
        }
        previous = Some(excluded);
        result.rest.push_str(before);
        result.rest.push(' ');
        cursor = end;
    }
    if result.any && conjunction {
        // Do not broaden a mixed "and/or" expression into an all-OR list.
        result.any = false;
        result.all_explicit = false;
    }
    result.rest.push_str(&text[cursor..]);
    result.rest = result.rest.trim().to_string();
    result
}

/// Only the current turn belongs here. A refinement inherits prior people
/// later, alongside the other prior filters, in merge_router_plan.
pub(in crate::chat) fn ground_people(text: &str, known: &[String], plan: &mut RouterPlan) {
    let (_, message) = extract_ocr(text);
    let people = extract(&message, known, Some(plan));
    let changed = plan.person_names != people.included
        || plan.exclude_person_names != people.excluded
        || plan.match_any_person != people.any;
    if changed {
        // A discarded name may also be in the generated reply or suggestions.
        // Let the server describe the actual matches after search.
        plan.assistant_reply.clear();
        plan.follow_up_suggestions.clear();
    }
    let mut applied = plan
        .person_names
        .iter()
        .chain(&plan.exclude_person_names)
        .chain(&people.included)
        .chain(&people.excluded)
        .cloned()
        .collect::<Vec<_>>();
    plan.match_any_person = people.any;
    plan.person_names = people.included;
    plan.exclude_person_names = people.excluded;

    // Models often repeat the entire request in the semantic field. A
    // vector search for "without Chris" can actually favor Chris.
    if applied.is_empty() || plan.ocr_terms.is_some() {
        return;
    }
    // The model can supply the correct subject as well as the mistaken name.
    // Keep its wording and order when no correction is needed.
    if !people.descriptions.is_empty() {
        applied.retain(|name| {
            !people
                .descriptions
                .iter()
                .any(|term| term.eq_ignore_ascii_case(name))
        });
    }
    if let Some(subject) = plan.semantic_query.as_ref().filter(|_| !applied.is_empty()) {
        if let Some(place) = &plan.location_query {
            applied.push(place.clone());
        }
        let leftover = extract(subject, &applied, None);
        if !leftover.included.is_empty() || !leftover.excluded.is_empty() {
            plan.semantic_query = extract_semantic_query(&leftover.rest);
        }
    }
    for noun in people.descriptions {
        let subject = plan.semantic_query.get_or_insert_with(String::new);
        if super::find_word_phrase_ci(subject, &noun).is_some() {
            continue;
        }
        if let Some((start, end)) = super::find_word_phrase_ci(subject, "person") {
            subject.replace_range(start..end, &noun);
        } else {
            if !subject.is_empty() {
                subject.push(' ');
            }
            subject.push_str(&noun);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unknown_indefinite_descriptions_return_to_visual_search() {
        let route = |message: &str, known: &[String], name: &str, subject: Option<&str>| {
            let mut plan = RouterPlan {
                person_names: vec![name.into()],
                semantic_query: subject.map(str::to_owned),
                ..Default::default()
            };
            ground_people(message, known, &mut plan);
            plan
        };
        let prompt = "Find photos of a smiling pilot in uniform";
        let plan = route(prompt, &[], "pilot", Some("smiling person in uniform"));
        assert!(plan.person_names.is_empty());
        assert_eq!(
            plan.semantic_query.as_deref(),
            Some("smiling pilot in uniform")
        );
        let unchanged = route(prompt, &[], "Pilot", Some("smiling pilot in uniform"));
        assert_eq!(unchanged.semantic_query, plan.semantic_query);
        let plan = route("Find an astronaut", &[], "Astronaut", None);
        assert!(plan.person_names.is_empty());
        assert_eq!(plan.semantic_query.as_deref(), Some("astronaut"));
        let named = route(prompt, &["Pilot Lin".into()], "pilot", None);
        assert_eq!(named.person_names, ["Pilot Lin"]);
        for message in [
            "Find a photo of alex",
            "Find a picture with alex",
            "Find a smiling Alex",
        ] {
            assert_eq!(
                route(message, &[], "Alex", None).person_names,
                ["Alex"],
                "{message}"
            );
        }
        let mut excluded = RouterPlan {
            exclude_person_names: vec!["pilot".into()],
            ..Default::default()
        };
        ground_people("photos without a pilot", &[], &mut excluded);
        assert_eq!(excluded.exclude_person_names, ["pilot"]);
        assert_eq!(excluded.semantic_query, None);
    }
}
