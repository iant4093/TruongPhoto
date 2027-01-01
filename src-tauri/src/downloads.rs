//! A webview can start another transfer before the first destination exists.
//! Reserve names across all URLs until the corresponding transfers finish.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(crate) struct Downloads {
    by_url: HashMap<String, Group>,
}

#[derive(Default)]
struct Group {
    pending: usize,
    names: Vec<String>,
}

impl Downloads {
    pub fn reserve(&mut self, url: &str, dir: &Path, suggested: &Path) -> Option<PathBuf> {
        fs::create_dir_all(dir).ok()?;
        // Both Windows and macOS commonly use case-insensitive volumes.
        let reserved: HashSet<_> = self
            .by_url
            .values()
            .flat_map(|group| group.names.iter().map(|name| name.to_lowercase()))
            .collect();
        let name = choose_name(suggested, |candidate| {
            if reserved.contains(&candidate.to_lowercase()) {
                return Some(false);
            }
            match fs::symlink_metadata(dir.join(candidate)) {
                Ok(_) => Some(false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Some(true),
                Err(_) => None,
            }
        })?;
        let dest = dir.join(&name);
        let group = self.by_url.entry(url.to_owned()).or_default();
        group.pending += 1;
        group.names.push(name);
        Some(dest)
    }

    pub fn finish(&mut self, url: &str) -> Option<String> {
        // WebKit and interrupted WebView2 transfers report only the URL.
        // With simultaneous retries we cannot tell which finished first.
        // Keep all their reservations and avoid guessing a toast filename.
        let group = self.by_url.get_mut(url)?;
        group.pending -= 1;
        if group.pending > 0 {
            return None;
        }
        let mut names = self.by_url.remove(url)?.names;
        if names.len() == 1 {
            names.pop()
        } else {
            None
        }
    }
}

fn choose_name(suggested: &Path, available: impl Fn(&str) -> Option<bool>) -> Option<String> {
    let name = suggested
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or("download.bin");
    if available(name)? {
        return Some(name.to_owned());
    }
    let stem = Path::new(name).file_stem()?.to_str()?;
    let ext = &name[stem.len()..];
    // This callback runs on the UI thread. Bound filesystem checks even
    // in a crowded folder. Never fall back to a known existing file.
    for i in 1..=36 {
        let number = if i <= 32 { i } else { getrandom::u32().ok()? };
        let suffix = format!(" ({number}){ext}");
        let mut end = stem.len().min(255usize.checked_sub(suffix.len())?);
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = format!("{}{suffix}", &stem[..end]);
        if available(&candidate)? {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_downloads_keep_existing_files_and_in_flight_names() {
        let dir = std::env::temp_dir().join(format!("tp-download-{}", getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        let existing = dir.join("trip.jpg");
        fs::write(&existing, b"original").unwrap();
        let mut downloads = Downloads::default();
        let file = Path::new("trip.jpg");
        let first = downloads.reserve("a", &dir, file).unwrap();
        let again = downloads.reserve("a", &dir, file).unwrap();
        assert_eq!(first, dir.join("trip (1).jpg"));
        assert_eq!(again, dir.join("trip (2).jpg"));
        assert_eq!(downloads.finish("a"), None);
        let other = downloads.reserve("b", &dir, file).unwrap();
        assert_eq!(other, dir.join("trip (3).jpg"));
        assert_eq!(downloads.finish("a"), None);
        fs::write(&other, b"second").unwrap();
        assert_eq!(downloads.finish("b").as_deref(), Some("trip (3).jpg"));
        assert!(downloads.by_url.is_empty());
        assert_eq!(downloads.reserve("c", &dir, file), Some(first));
        let upper = Path::new("TRIP (1).JPG");
        assert_ne!(
            downloads.reserve("d", &dir, upper).unwrap(),
            dir.join(upper)
        );
        assert_eq!(downloads.finish("missing"), None);
        assert!(downloads.reserve("e", &existing, file).is_none());
        assert_eq!(fs::read(&existing).unwrap(), b"original");
        assert_eq!(fs::read(&other).unwrap(), b"second");
        fs::remove_file(other).unwrap();
        fs::remove_file(existing).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn naming_stops_on_errors_and_never_reuses_an_occupied_path() {
        let file = Path::new("trip.raw.jpg");
        assert!(choose_name(file, |_| Some(false)).is_none());
        assert!(choose_name(file, |_| None).is_none());
        assert_eq!(
            choose_name(file, |s| Some(s != "trip.raw.jpg")).as_deref(),
            Some("trip.raw (1).jpg")
        );
        let long = format!("{}.rw2", "雪".repeat(83));
        let copy = choose_name(Path::new(&long), |s| Some(s != long)).unwrap();
        assert!(copy.len() <= 255 && copy.ends_with(" (1).rw2"));
    }
}
