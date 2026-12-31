//! German speech. The model always gets the user's own words. This module only tells the voice loop
//! which words stop or drop a task and which ones still belong to the running one.

/// Words that English does not share. "was", "die", "in" or "also" would prove nothing.
const GERMAN: &[&str] = &[
    "aber", "alle", "alles", "auch", "auf", "aus", "bei", "bitte", "da", "dann", "das", "dass", "davor", "dein",
    "deine", "dem", "den", "der", "dich", "diese", "diesen", "dieser", "dieses", "dir", "doch", "dort", "du", "ein",
    "eine", "einem", "einen", "einer", "erledigt", "erst", "es", "euch", "falsch", "fertig", "frag", "für", "ganz",
    "genau", "gerade", "geh", "gut", "habe", "haben", "hast", "heute", "hier", "ich", "ihm", "ihn", "ihr", "im",
    "immer", "ist", "ja", "jetzt", "kann", "kannst", "kein", "keine", "keinen", "können", "leg", "letzte", "letzten",
    "mach", "mal", "mein", "meine", "meinen", "mich", "mir", "mit", "morgen", "muss", "musst", "nach", "nee",
    "nein", "neu", "neue", "neuen", "nicht", "nichts", "noch", "nochmal", "nur", "nächste", "nächsten", "ob", "oben",
    "oder", "offen", "öffne", "sag", "schau", "schick", "schon", "schreib", "sehr", "sein", "sich", "sie", "sind", "soll",
    "sollst", "sollte", "sondern", "starte", "steht", "und", "uns", "unten", "vom", "von", "vor", "vorher", "warte",
    "warum", "weil", "weiter", "welche", "welchen", "wenn", "wer", "wie", "wieder", "wir", "wird", "wurde", "zeig",
    "zu", "zum", "zur", "zurück",
];
const ENGLISH: &[&str] = &[
    "a", "and", "are", "at", "click", "close", "could", "done", "failed", "for", "from", "has", "have", "i", "is",
    "it", "make", "my", "no", "not", "of", "on", "open", "opened", "please", "show", "stopped", "that", "the",
    "this", "to", "what", "with", "yes", "you", "your",
];

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase)
}

/// Above zero when the text has more German than English words, below zero the other way round.
pub fn lean(text: &str) -> i32 {
    let (mut german, mut umlauts, mut english) = (0, 0, 0);
    for w in words(text) {
        if GERMAN.contains(&w.as_str()) {
            german += 1;
        } else if w.contains(['ä', 'ö', 'ü', 'ß']) {
            umlauts += 1;
        } else if ENGLISH.contains(&w.as_str()) {
            english += 1;
        }
    }
    // Turkish and Swedish have umlauts too, so they only count next to a German word.
    german + if german > 0 { umlauts } else { 0 } - english
}

/// Words too frequent to say what a sentence is about.
pub fn is_common(word: &str) -> bool {
    GERMAN.contains(&word)
}

fn fold(text: &str) -> String {
    text.trim().trim_end_matches(['.', '!', '?', ',', '…']).to_lowercase()
}

/// Matches complete German commands only, so dictated text reaches the model unchanged.
pub fn command(text: &str) -> Option<String> {
    Some(match fold(text).as_str() {
        "stopp" | "stop" | "brich ab" | "brich das ab" | "hör auf" => "stop",
        "vergiss das" | "vergiss es" | "lass das" | "lass es" | "doch nicht" | "nein doch nicht" | "nein, doch nicht"
        | "hat sich erledigt" | "das hat sich erledigt" => "never mind",
        _ => return None,
    }.into())
}

/// The command, also as an opening: "Vergiss das, öffne Chrome". "Vergiss das nicht" stays as it is.
pub fn interpret(raw: &str) -> Option<String> {
    // Not a `command`, because that one acts on the first words of "Abbrechen anklicken" already.
    if matches!(fold(raw).as_str(), "abbrechen" | "abbruch" | "aufhören") {
        return Some("stop".into());
    }
    command(raw).or_else(|| {
        let (lead, rest) = raw.split_once([',', '.'])?;
        (command(lead).as_deref() == Some("never mind") && !rest.trim().is_empty())
            .then(|| format!("never mind, {}", rest.trim().to_lowercase()))
    })
}

/// The recognizer ends a broken-off sentence with dots, or it stops at a word that needs another one.
pub fn is_unfinished(raw: &str) -> bool {
    let text = raw.trim();
    if text.ends_with('?') || lean(text) <= 0 {
        return false;
    }
    if text.ends_with("...") || text.ends_with('…') {
        return true;
    }
    let text = fold(text);
    text.ends_with(" am besten")
        || text.rsplit(' ').next().is_some_and(|last| matches!(
            last,
            "und" | "oder" | "aber" | "dass" | "ob" | "weil" | "wenn" | "der" | "den" | "dem" | "eine" | "einen"
                | "einem" | "im" | "am" | "zum" | "zur" | "vom" | "äh" | "ähm"
        ))
}

pub fn is_thanks(raw: &str) -> bool {
    let text = fold(raw).replace(',', "");
    let mut text = text.as_str();
    while let Some(rest) = ["ah ", "ach ", "oh ", "okay ", "ok ", "ja ", "gut "].iter().find_map(|p| text.strip_prefix(p)) {
        text = rest.trim_start();
    }
    matches!(
        text,
        "danke" | "danke dir" | "danke schön" | "dankeschön" | "vielen dank" | "super" | "perfekt" | "prima" | "toll"
            | "sehr gut" | "genau" | "alles klar" | "verstehe" | "verstanden" | "so ist gut" | "passt" | "passt so"
    )
}

/// The new words change what was asked, so steps planned for the old wording must not run.
pub fn corrects(raw: &str) -> bool {
    let text = fold(raw);
    let first = words(&text).next().unwrap_or_default();
    matches!(first.as_str(), "nein" | "ne" | "nee" | "nicht" | "sondern" | "falsch" | "warte" | "stattdessen")
        || ["doch nicht", "ich meine", "ich meinte", "noch nicht"].iter().any(|p| text.starts_with(p))
        || [" nicht abschicken", " nicht absenden", " nicht senden"].iter().any(|p| text.contains(p))
}

/// Whether the words belong to the running request. People pause in the middle of a sentence, so
/// German speech stays with it unless the user names a new topic.
pub fn continues(active: &str, incoming: &str) -> bool {
    // One shared word such as the French "du" is no proof on its own.
    let own = lean(incoming);
    let text = fold(incoming);
    (own > 1 || own >= 0 && lean(active) > 0)
        && !["neues thema", "anderes thema", "andere frage", "jetzt was anderes", "jetzt etwas anderes"]
            .iter()
            .any(|p| text.starts_with(p))
}

/// The user points back to something said earlier.
pub fn refers_back(text: &str) -> bool {
    words(text).any(|w| matches!(
        w.as_str(),
        "vorhin" | "vorher" | "vorherige" | "vorherigen" | "vorigen" | "nochmal" | "wieder" | "schon" | "gerade"
            | "gesagt" | "letzte" | "letzten" | "anderen" | "zurück" | "aufgeschrieben"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn german_stop_and_drop_phrases_never_match_dictation() {
        for (text, want) in [
            ("Stopp!", Some("stop")),
            ("Brich ab.", Some("stop")),
            ("Abbrechen", Some("stop")),
            ("Vergiss das.", Some("never mind")),
            ("Vergiss das, öffne Chrome", Some("never mind, öffne chrome")),
            ("Vergiss das nicht", None),
            ("Schreib ihm, er soll aufhören", None),
        ] {
            assert_eq!(interpret(text).as_deref(), want, "{text}");
        }
    }

    #[test]
    fn umlauts_alone_are_not_german() {
        assert!(lean("Görüntü ayarlarını aç") <= 0 && lean("Öffne die Übersicht") > 1);
        assert!(command("Abbrechen").is_none(), "may be the start of a longer sentence");
    }

    #[test]
    fn broken_off_sentences_wait_for_the_rest() {
        for text in ["Frag mal Anna, ob das...", "Er soll am besten", "Du sollst…", "Sag ihm, dass"] {
            assert!(is_unfinished(text), "{text}");
        }
        for text in ["Logg mich da ein", "Öffne die Übersicht.", "Läuft das noch?", "Open the...", "Scroll down...", "Mach das Fenster zu"] {
            assert!(!is_unfinished(text), "{text}");
        }
    }
}
