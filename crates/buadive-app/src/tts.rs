//! Optional Windows speech. Only the final answer goes to the local process, through stdin.
use crate::install::piper::{self, Voice};
use anyhow::{anyhow, ensure, Result};
use buadive_voice::{SpeechFeedbackGuard, VoiceEngine};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
};

/// A single consumer owns the speaker. A new request supersedes the previous answer.
pub struct Speaker {
    pending: watch::Sender<Option<String>>,
    guard: SpeechFeedbackGuard,
}

impl Speaker {
    pub fn start(rt: &tokio::runtime::Runtime, voice: VoiceEngine) -> Self {
        let (pending, mut requests) = watch::channel::<Option<String>>(None);
        let guard = voice.speech_guard().clone();
        rt.spawn(async move {
            while requests.changed().await.is_ok() {
                let Some(text) = requests.borrow_and_update().clone() else {
                    continue;
                };
                let guard = voice.speech_guard();
                let Ok(dir) = piper::directory() else {
                    continue;
                };
                if !piper::ready(&dir) {
                    continue;
                }
                let Some(spoken) = guard.begin_utterance(&text, 0) else {
                    continue;
                };
                // A new task may have replaced the reply during the disk checks.
                if requests.has_changed().unwrap_or(true) {
                    guard.cancel_on_barge_in();
                    continue;
                }
                voice.monitor_feedback();
                crate::notch::wake();
                let (tx, rx) = mpsc::channel(6);
                let active = guard.clone();
                let reader = voice_for(&spoken);
                let device = tokio::task::spawn_blocking(move || {
                    buadive_voice::play_speech(rx, reader.sample_rate(), active)
                });
                let result = tokio::select! {
                    result = synthesize(&dir, reader, &spoken, tx) => result,
                    _ = interrupted(guard) => Ok(()),
                };
                if let Err(e) = result {
                    tracing::warn!("Local speech synthesis failed: {e:#}");
                }
                if let Ok(Err(e)) = device.await {
                    tracing::warn!("Local speech playback failed: {e:#}");
                }
                guard.finish_utterance();
                crate::notch::wake();
            }
        });
        Self { pending, guard }
    }

    pub fn stop(&self) {
        self.pending.send_replace(None);
        self.guard.cancel_on_barge_in();
    }

    pub fn read(&self, answer: &str) {
        if self.guard.mode() != buadive_core::VoiceFeedbackMode::Silent && !answer.trim().is_empty()
        {
            self.pending.send_replace(Some(answer.to_owned()));
        }
    }
}

async fn interrupted(guard: &SpeechFeedbackGuard) {
    while guard.is_speaking() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Common words that the other language does not have. "was", "die" or "in" would prove nothing.
const GERMAN_WORDS: &[&str] = &[
    "der", "das", "den", "dem", "und", "ist", "sind", "nicht", "ein", "eine", "einen", "kein", "keine", "ich", "du",
    "dir", "dich", "dein", "deine", "es", "mit", "auf", "für", "von", "zu", "zum", "zur", "im", "noch", "nur", "schon",
    "bei", "habe", "hast", "wurde", "wird", "fertig", "erledigt", "offen", "ja", "nein",
];
const ENGLISH_WORDS: &[&str] = &[
    "the", "a", "and", "is", "are", "not", "no", "yes", "you", "your", "i", "it", "this", "that", "to", "of",
    "for", "with", "from", "on", "at", "has", "have", "done", "opened", "could", "failed", "stopped",
];

/// Picks the voice by counting typical words. A tie, such as a bare number, is read in German.
fn voice_for(text: &str) -> Voice {
    let (mut german, mut english) = (0, 0);
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let word = word.to_lowercase();
        german += usize::from(
            GERMAN_WORDS.contains(&word.as_str()) || word.contains(['ä', 'ö', 'ü', 'ß']),
        );
        english += usize::from(ENGLISH_WORDS.contains(&word.as_str()));
    }
    if english > german { Voice::English } else { Voice::German }
}

const MONTHS: &[&str] = &[
    "Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August", "September", "Oktober", "November",
    "Dezember",
];
const DAYS: &[&str] = &[
    "erst", "zweit", "dritt", "viert", "fünft", "sechst", "siebt", "acht", "neunt", "zehnt", "elft", "zwölft",
    "dreizehnt", "vierzehnt", "fünfzehnt", "sechzehnt", "siebzehnt", "achtzehnt", "neunzehnt", "zwanzigst",
    "einundzwanzigst", "zweiundzwanzigst", "dreiundzwanzigst", "vierundzwanzigst", "fünfundzwanzigst",
    "sechsundzwanzigst", "siebenundzwanzigst", "achtundzwanzigst", "neunundzwanzigst", "dreißigst",
    "einunddreißigst",
];

/// Piper ends the sentence at "30. Dezember" and "Nr. 5", and says "Uhr" twice for "14:30 Uhr".
fn spell_out_german(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut words = text.split_whitespace().peekable();
    let mut previous = "";
    while let Some(word) = words.next() {
        let next = words.peek().copied().unwrap_or_default();
        let after_uhr = next
            .strip_prefix("Uhr")
            .filter(|rest| !rest.starts_with(char::is_alphanumeric));
        let clock = word.split_once(':').filter(|(hours, minutes)| {
            minutes.len() == 2 && hours.parse::<u8>().is_ok() && minutes.parse::<u8>().is_ok()
        });
        let day = word
            .strip_suffix('.')
            .and_then(|day| day.parse::<usize>().ok())
            .and_then(|day| DAYS.get(day.wrapping_sub(1)))
            .filter(|_| MONTHS.contains(&next.trim_matches(|c: char| !c.is_alphabetic())));
        out.push(if let (Some((hours, minutes)), Some(rest)) = (clock, after_uhr) {
            if minutes == "00" {
                hours.to_owned()
            } else {
                words.next();
                format!("{word}{rest}")
            }
        } else if let Some(day) = day {
            format!("{day}{}", if previous.eq_ignore_ascii_case("der") { "e" } else { "en" })
        } else {
            let full = match (word, next) {
                ("z.", "B.") | ("d.", "h.") => {
                    words.next();
                    if word == "z." { "zum Beispiel" } else { "das heißt" }
                }
                ("z.B.", _) => "zum Beispiel",
                ("bzw.", _) => "beziehungsweise",
                ("ca.", _) => "circa",
                ("inkl.", _) => "inklusive",
                ("Nr.", _) => "Nummer",
                _ => word,
            };
            full.to_owned()
        });
        previous = word;
    }
    out.join(" ")
}

/// Piper would read an emoji by its name. Chat titles often start with one.
fn without_emoji(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(*c as u32, 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0x1F000..=0x1FAFF | 0xFE0F | 0x200D))
        .collect()
}

/// Feed bounded lines for low time to first audio. Never split UTF-8 inside a code point.
fn phrases(text: &str) -> String {
    let mut out = String::new();
    let mut len = 0;
    for word in text.split_whitespace() {
        if len > 0 {
            if len >= 180 || (len >= 65 && out.ends_with(['.', '?', '!'])) {
                out.push('\n');
                len = 0;
            } else {
                out.push(' ');
            }
        }
        for c in word.chars() {
            if len == 300 {
                out.push('\n');
                len = 0;
            }
            out.push(c);
            len += 1;
        }
    }
    out.push('\n');
    out
}

async fn synthesize(
    dir: &Path,
    voice: Voice,
    text: &str,
    audio: mpsc::Sender<Vec<i16>>,
) -> Result<()> {
    let text = without_emoji(text);
    let lines = phrases(&match voice {
        Voice::English => text,
        Voice::German => spell_out_german(&text),
    });
    let mut child = tokio::process::Command::new(dir.join("piper/piper.exe"))
        .current_dir(dir)
        .args(["--model", voice.model(), "--output_raw"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("Missing Piper input"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Missing Piper audio"))?;
    let write = async move {
        stdin.write_all(lines.as_bytes()).await?;
        drop(stdin);
        Ok::<_, anyhow::Error>(())
    };
    let read = async move {
        let mut buf = [0u8; 4096];
        let mut spare = 0;
        let mut received = false;
        loop {
            let n = tokio::time::timeout(Duration::from_secs(30), stdout.read(&mut buf[spare..]))
                .await??;
            if n == 0 {
                break;
            }
            let used = spare + n;
            let pcm = buf[..used]
                .chunks_exact(2)
                .map(|s| i16::from_le_bytes([s[0], s[1]]))
                .collect();
            spare = used % 2;
            if spare != 0 {
                buf[0] = buf[used - 1];
            }
            if used >= 2 {
                audio
                    .send(pcm)
                    .await
                    .map_err(|_| anyhow!("Playback closed"))?;
                received = true;
            }
        }
        ensure!(
            received && spare == 0,
            "Missing or incomplete speech samples"
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(write, read)?;
    ensure!(child.wait().await?.success(), "Piper exited with an error");
    Ok(())
}

#[test]
fn long_replies_keep_all_words_and_bound_the_first_chunk() {
    let text = format!("{}{}", "A short sentence. ".repeat(42), "語".repeat(601));
    let split = phrases(&text);
    assert!(split.lines().count() > 4);
    assert!(split.lines().all(|line| line.chars().count() <= 340));
    assert_eq!(
        text.split_whitespace().collect::<String>(),
        split.split_whitespace().collect::<String>()
    );
}

#[test]
fn replies_are_read_in_their_own_language() {
    for (text, want) in [
        ("Du hast 73 offene Tickets.", Voice::German),
        ("Fertig.", Voice::German),
        ("Die Seite \"The Settings\" ist offen und nicht gespeichert.", Voice::German),
        ("73", Voice::German),
        ("The website is ready.", Voice::English),
        ("Done.", Voice::English),
        ("The email from Müller is open.", Voice::English),
    ] {
        assert_eq!(voice_for(text), want, "{text}");
    }
}

#[test]
fn german_dates_times_and_abbreviations_are_spelled_out() {
    for (text, want) in [
        ("Fällig am 30. Dezember, der 3. März ist frei.", "Fällig am dreißigsten Dezember, der dritte März ist frei."),
        ("Es sind 30. Danach folgt IT-257.", "Es sind 30. Danach folgt IT-257."),
        ("Von 9:00 Uhr bis 14:30 Uhr.", "Von 9 Uhr bis 14:30."),
        ("Die 14:30 Uhrzeit", "Die 14:30 Uhrzeit"),
        ("Ticket Nr. 5, z. B. ca. 2 kg", "Ticket Nummer 5, zum Beispiel circa 2 kg"),
    ] {
        assert_eq!(spell_out_german(text), want);
    }
    assert_eq!(without_emoji("👀 🖥️ Straße „A“ – 5 €"), "  Straße „A“ – 5 €");
}

#[tokio::test]
#[ignore = "Downloads pinned Windows Piper voices into a test folder and synthesizes without playing audio"]
async fn verify_local_voice() -> Result<()> {
    let dir = std::env::var_os("BUADIVE_PIPER_TEST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("buadive-piper-{}", std::process::id()))
        });
    piper::install(dir.clone(), |_| {}).await?;
    ensure!(piper::ready(&dir));
    for (voice, text) in [
        (Voice::English, "Hello, this is a local voice test."),
        (Voice::German, "Hallo, das ist ein Test der deutschen Stimme."),
    ] {
        let (tx, mut rx) = mpsc::channel(6);
        let consume = async {
            let mut samples: Vec<i16> = Vec::new();
            while let Some(block) = rx.recv().await {
                samples.extend(block);
            }
            ensure!(samples.len() > 8000 && samples.iter().any(|s| s.unsigned_abs() > 500));
            println!("{voice:?}: received {} real {} Hz samples", samples.len(), voice.sample_rate());
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(synthesize(&dir, voice, text, tx), consume)?;
    }

    // Umlauts must survive the pipe. The debug log prints the phonemes.
    let mut child = tokio::process::Command::new(dir.join("piper/piper.exe"))
        .current_dir(&dir)
        .args(["--model", Voice::German.model(), "--output_raw", "--debug"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("Missing Piper input"))?;
    stdin.write_all("Größe\n".as_bytes()).await?;
    drop(stdin);
    let log = child.wait_with_output().await?.stderr;
    ensure!(String::from_utf8_lossy(&log).contains("øː"), "Umlauts are not read correctly");
    Ok(())
}
