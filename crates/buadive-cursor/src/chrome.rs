//! Chrome profiles. Chrome opens a link from outside in the profile whose window was used last, so a
//! link that belongs to another profile has to name it.
use anyhow::{bail, Result};
use parking_lot::Mutex;
#[cfg(any(windows, test))]
use serde_json::Value;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeProfile {
    /// Folder name, as `--profile-directory` expects it.
    pub dir: String,
    pub name: String,
    /// What Chrome adds to the accessible name of its windows, such as "Anna (Work)".
    pub label: String,
}

impl ChromeProfile {
    /// Whether the accessible name of a window ends with this profile.
    pub fn is_named_in(&self, window_name: &str) -> bool {
        window_name
            .trim()
            .strip_suffix(self.label.as_str())
            .is_some_and(|page| page.trim_end().ends_with(['-', '–', '—']))
    }

    pub(crate) fn launch_args(&self, url: &str) -> String {
        let url = url.replace('"', "%22").replace('\\', "%5C");
        format!("--profile-directory=\"{}\" \"{url}\"", self.dir)
    }
}

#[cfg(any(windows, test))]
fn parse(state: &Value) -> Vec<ChromeProfile> {
    let Some(entries) = state.pointer("/profile/info_cache").and_then(Value::as_object) else {
        return Vec::new();
    };
    let read = |dir: &String, info: &Value| {
        let text = |key: &str| info[key].as_str().unwrap_or_default().trim().to_string();
        let name = text("name");
        let person = [text("gaia_given_name"), text("gaia_name")].into_iter().find(|n| !n.is_empty());
        let person = person.filter(|p| !p.eq_ignore_ascii_case(&name));
        let default_name = info["is_using_default_name"] == true;
        (!name.is_empty() && !dir.contains('"')).then(|| (dir.clone(), name, person, default_name))
    };
    let found: Vec<_> = entries.iter().filter_map(|(dir, info)| read(dir, info)).collect();
    found
        .iter()
        .map(|(dir, name, person, default_name)| {
            // Chrome leaves out a name like "Person 1" unless two profiles belong to the same person.
            let shared = found.iter().filter(|other| other.2 == *person).count() > 1;
            let label = match person {
                Some(person) if *default_name && !shared => person.clone(),
                Some(person) => format!("{person} ({name})"),
                None => name.clone(),
            };
            ChromeProfile { dir: dir.clone(), name: name.clone(), label }
        })
        .collect()
}

#[cfg(windows)]
fn load() -> (Vec<ChromeProfile>, bool) {
    let state = std::env::var_os("LOCALAPPDATA")
        .map(|dir| std::path::PathBuf::from(dir).join(r"Google\Chrome\User Data\Local State"))
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let profiles = state.map(|state| parse(&state)).unwrap_or_default();
    let opens_links = profiles.len() > 1 && opens_links();
    (profiles, opens_links)
}

#[cfg(not(windows))]
fn load() -> (Vec<ChromeProfile>, bool) {
    (Vec::new(), false)
}

/// Whether Chrome is the default browser. Counts as yes when Windows does not say.
#[cfg(windows)]
fn opens_links() -> bool {
    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_NONE, ASSOCSTR_EXECUTABLE};
    let mut path = [0u16; 520];
    let mut len = path.len() as u32;
    let found = unsafe {
        AssocQueryStringW(ASSOCF_NONE, ASSOCSTR_EXECUTABLE, w!("https"), PCWSTR::null(), PWSTR(path.as_mut_ptr()), &mut len)
    };
    let end = path.iter().position(|c| *c == 0).unwrap_or(0);
    found.is_err() || String::from_utf16_lossy(&path[..end]).to_ascii_lowercase().ends_with("chrome.exe")
}

/// All profiles, and whether every link has to name one.
fn state() -> (Vec<ChromeProfile>, bool) {
    static CACHE: Mutex<Option<(Instant, (Vec<ChromeProfile>, bool))>> = Mutex::new(None);
    let mut cache = CACHE.lock();
    if let Some((at, state)) = cache.as_ref() {
        if at.elapsed() < Duration::from_secs(60) {
            return state.clone();
        }
    }
    let state = load();
    *cache = Some((Instant::now(), state.clone()));
    state
}

/// The profiles a link must choose from. Empty when there is nothing to choose.
pub fn choices() -> Vec<ChromeProfile> {
    let (profiles, must_choose) = state();
    if must_choose { profiles } else { Vec::new() }
}

/// The profile a page should open in. `None` leaves it to the default browser.
pub fn pick(wanted: Option<&str>) -> Result<Option<ChromeProfile>> {
    let (profiles, must_choose) = state();
    choose(&profiles, must_choose, wanted)
}

pub fn list(profiles: &[ChromeProfile]) -> String {
    profiles.iter().map(|p| format!("{:?}", p.label)).collect::<Vec<_>>().join(", ")
}

fn choose(profiles: &[ChromeProfile], must_choose: bool, wanted: Option<&str>) -> Result<Option<ChromeProfile>> {
    let Some(wanted) = wanted.map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()) else {
        if must_choose {
            bail!("Nothing opened. Chrome has several profiles here, so open_url needs \"profile\" with the one this page belongs to: {}", list(profiles));
        }
        return Ok(None);
    };
    if profiles.is_empty() {
        return Ok(None);
    }
    let mut hits: Vec<_> = profiles
        .iter()
        .filter(|p| [&p.label, &p.name, &p.dir].iter().any(|n| n.to_lowercase() == wanted))
        .collect();
    if hits.is_empty() {
        hits = profiles.iter().filter(|p| p.label.to_lowercase().contains(&wanted)).collect();
    }
    match hits[..] {
        [one] => Ok(Some(one.clone())),
        _ => bail!("Nothing opened. {wanted:?} is not exactly one Chrome profile. Choose from: {}", list(profiles)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profiles() -> Vec<ChromeProfile> {
        parse(&json!({"profile": {"info_cache": {
            "Default": {"name": "Acme", "gaia_given_name": "Anna", "gaia_name": "Anna Example"},
            "Profile 1": {"name": "Acme USA", "gaia_given_name": "Anna"},
            "Profile 3": {"name": "Anna Example", "gaia_given_name": "Anna"},
            "Profile 4": {"name": "Guests"},
            "Profile 5": {"name": "Person 2", "gaia_given_name": "Ben", "is_using_default_name": true}
        }}}))
    }

    #[test]
    fn labels_match_the_names_chrome_shows() {
        let all = profiles();
        let labels: Vec<_> = all.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["Anna (Acme)", "Anna (Acme USA)", "Anna (Anna Example)", "Guests", "Ben"]);
        let window = "Shop - Google Chrome - Anna (Acme USA)";
        let shown: Vec<_> = all.iter().filter(|p| p.is_named_in(window)).map(|p| p.dir.as_str()).collect();
        assert_eq!(shown, ["Profile 1"]);
        assert!(!all.iter().any(|p| p.is_named_in("Shop - Google Chrome - Anna (Acme U…")));
        assert!(!all[3].is_named_in("About our Guests"));
        assert!(parse(&json!({})).is_empty());
    }

    #[test]
    fn a_link_never_opens_in_a_guessed_profile() {
        let all = profiles();
        let dir = |wanted| choose(&all, true, Some(wanted)).ok().flatten().map(|p| p.dir);
        assert_eq!(dir("Anna (Acme)").as_deref(), Some("Default"));
        assert_eq!(dir("acme").as_deref(), Some("Default"));
        assert_eq!(dir("usa").as_deref(), Some("Profile 1"));
        assert_eq!(dir("Profile 3").as_deref(), Some("Profile 3"));
        assert_eq!(dir("Anna"), None);
        assert_eq!(dir("Work"), None);

        let unnamed = choose(&all, true, None).unwrap_err().to_string();
        assert!(unnamed.contains("\"Anna (Acme USA)\""), "{unnamed}");
        assert_eq!(choose(&all, false, Some(" ")).unwrap(), None);
        assert_eq!(choose(&[], false, Some("Work")).unwrap(), None);
    }

    #[test]
    fn an_address_cannot_add_launch_switches() {
        let args = profiles()[1].launch_args("https://example.com/a\" --load-extension=\"c:\\x\\");
        assert_eq!(args, "--profile-directory=\"Profile 1\" \"https://example.com/a%22 --load-extension=%22c:%5Cx%5C\"");
    }
}
