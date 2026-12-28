/// Match spelling across keyboards and pasted whitespace in pickers and
/// chat. Preserve accents and the original display name. Never use the
/// broader lookup comparison as permission to merge two profiles.
pub fn person_lookup_key(name: &str) -> String {
    let mut key = String::with_capacity(name.len());
    for word in name.split_whitespace() {
        if !key.is_empty() {
            key.push(' ');
        }
        key.push_str(word);
    }
    if key.is_ascii() {
        key.make_ascii_lowercase();
        key
    } else {
        icu_normalizer::ComposingNormalizer::new_nfc()
            .normalize(&key)
            .to_lowercase()
    }
}
