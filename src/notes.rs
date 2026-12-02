//! Notes API. Another tool of the owner (a dashboard, a script) adds a note to
//! the vault with a fixed key, without going through Claude: `POST /api/notes`.
//! Each note becomes a new page in one folder, and nothing is ever replaced.
//! Remote mode only, and only when the owner gave a key file. The route is
//! meant for a private network: keep it away from the public address in the
//! reverse proxy when the other tool runs next to the server.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::apply::add_note;
use crate::vault::Vault;

pub const DEFAULT_FOLDER: &str = "raw/notes";
pub const MIN_KEY_CHARS: usize = 32;
/// Largest request accepted, JSON included.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_PROPERTIES: usize = 20;
const MAX_KEY_NAME_CHARS: usize = 32;
const MAX_VALUE_CHARS: usize = 500;
const MAX_TITLE_CHARS: usize = 200;
const MAX_SOURCE_CHARS: usize = 40;
const MAX_SLUG_CHARS: usize = 60;

/// Where notes go and the key that lets a client add them. Never printed.
#[derive(Clone)]
pub struct NotesAccess {
    pub key: String,
    pub folder: String,
}

impl std::fmt::Debug for NotesAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotesAccess")
            .field("folder", &self.folder)
            .finish_non_exhaustive()
    }
}

/// Reads the key the owner put in a file, surrounding spaces removed.
pub fn read_key_file(path: &Path) -> Result<String> {
    let key = std::fs::read_to_string(path)
        .with_context(|| format!("could not read the notes key file {}", path.display()))?;
    let key = key.trim().to_string();
    check_key(&key)?;
    Ok(key)
}

fn check_key(key: &str) -> Result<()> {
    if key.chars().count() < MIN_KEY_CHARS {
        bail!(
            "the notes key must be at least {MIN_KEY_CHARS} characters long \
             (generate one with: openssl rand -hex 32)"
        );
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("the notes key must not contain spaces or control characters");
    }
    Ok(())
}

struct Inner {
    vault: Vault,
    key_hash: [u8; 32],
    folder: String,
}

#[derive(Clone)]
pub struct Notes(Arc<Inner>);

/// Never prints the key.
impl std::fmt::Debug for Notes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Notes")
    }
}

impl Notes {
    pub fn new(vault: Vault, access: &NotesAccess) -> Result<Self> {
        check_key(&access.key)?;
        let folder = Vault::normalize_any(&access.folder)?;
        vault.check_writable(&folder)?;
        if vault.root().join(&folder).is_file() {
            bail!("{folder} is a file, not a folder");
        }
        Ok(Self(Arc::new(Inner {
            vault,
            key_hash: Sha256::digest(access.key.as_bytes()).into(),
            folder,
        })))
    }

    /// Compares hashes, in constant time: the key itself is never compared.
    fn accepts(&self, headers: &HeaderMap) -> bool {
        let Some(token) = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return false;
        };
        let hash: [u8; 32] = Sha256::digest(token.trim().as_bytes()).into();
        hash.ct_eq(&self.0.key_hash).into()
    }
}

/// What a client sends. Unknown fields are refused, so that a typo is not
/// silently ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    /// RFC 3339 date and time, with an offset: the file name starts with it.
    #[serde(default)]
    pub date: Option<String>,
    /// Front matter of the page, in the order given.
    #[serde(default)]
    pub properties: Properties,
    /// Who sends the note, for the commit message.
    #[serde(default)]
    pub source: Option<String>,
}

/// A JSON object whose order is kept.
#[derive(Debug, Default)]
pub struct Properties(pub Vec<(String, String)>);

impl<'de> Deserialize<'de> for Properties {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Ordered;
        impl<'de> Visitor<'de> for Ordered {
            type Value = Properties;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object of text values")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Properties, A::Error> {
                let mut pairs: Vec<(String, String)> = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if pairs.iter().any(|(k, _)| *k == key) {
                        return Err(de::Error::custom(format!("property {key} given twice")));
                    }
                    pairs.push((key, value));
                }
                Ok(Properties(pairs))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Properties, E> {
                Ok(Properties::default())
            }
        }
        deserializer.deserialize_any(Ordered)
    }
}

/// A note ready to be written: where, what, and the commit message.
#[derive(Debug, PartialEq)]
pub struct PreparedNote {
    /// File name without the folder nor `.md`; a suffix is added on a clash.
    pub stem: String,
    pub content: String,
    pub reason: String,
}

fn single_line(what: &str, value: &str, max_chars: usize) -> Result<String> {
    let value = value.trim();
    if value.chars().count() > max_chars {
        bail!("{what} is too long (limit: {max_chars} characters)");
    }
    if value.chars().any(char::is_control) {
        bail!("{what} must be a single line of text");
    }
    Ok(value.to_string())
}

/// A YAML double-quoted scalar: only `\` and `"` need escaping once control
/// characters are refused.
fn yaml_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn is_key_name(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_NAME_CHARS
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Letters of the title in lowercase ASCII, other characters as dashes.
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars().flat_map(char::to_lowercase) {
        let plain = match c {
            'a'..='z' | '0'..='9' => Some(c.to_string()),
            'à' | 'â' | 'ä' | 'á' | 'ã' | 'å' => Some("a".into()),
            'ç' => Some("c".into()),
            'é' | 'è' | 'ê' | 'ë' => Some("e".into()),
            'î' | 'ï' | 'í' | 'ì' => Some("i".into()),
            'ô' | 'ö' | 'ó' | 'ò' | 'õ' | 'ø' => Some("o".into()),
            'ù' | 'û' | 'ü' | 'ú' => Some("u".into()),
            'ÿ' | 'ý' => Some("y".into()),
            'ñ' => Some("n".into()),
            'œ' => Some("oe".into()),
            'æ' => Some("ae".into()),
            'ß' => Some("ss".into()),
            _ => None,
        };
        match plain {
            Some(text) => out.push_str(&text),
            None if !out.ends_with('-') && !out.is_empty() => out.push('-'),
            None => {}
        }
    }
    let mut slug: String = out.chars().take(MAX_SLUG_CHARS).collect();
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "note".to_string()
    } else {
        slug
    }
}

fn two_digits(text: &str, max: u32) -> Option<u32> {
    if text.len() != 2 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|n| *n <= max)
}

/// `YYYY-MM-DD-HHMM` from an RFC 3339 date and time, in its own offset.
pub fn date_prefix(date: &str) -> Result<String> {
    let invalid = || {
        anyhow::anyhow!("date must be an RFC 3339 date and time, such as 2026-12-02T23:40:00+01:00")
    };
    let date = date.trim();
    let bytes = date.as_bytes();
    if bytes.len() < 20 || !date.is_ascii() {
        return Err(invalid());
    }
    let year = &date[0..4];
    let shape = year.bytes().all(|b| b.is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && matches!(bytes[10], b'T' | b't' | b' ')
        && bytes[13] == b':'
        && bytes[16] == b':';
    if !shape {
        return Err(invalid());
    }
    let month = two_digits(&date[5..7], 12).filter(|m| *m >= 1);
    let day = two_digits(&date[8..10], 31).filter(|d| *d >= 1);
    let hour = two_digits(&date[11..13], 23);
    let minute = two_digits(&date[14..16], 59);
    let second = two_digits(&date[17..19], 60);
    if month.is_none() || day.is_none() || hour.is_none() || minute.is_none() || second.is_none() {
        return Err(invalid());
    }
    // Fraction of a second, then the offset.
    let mut rest = &date[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Err(invalid());
        }
        rest = &fraction[digits..];
    }
    let offset_ok = rest.eq_ignore_ascii_case("z")
        || (rest.len() == 6
            && matches!(rest.as_bytes()[0], b'+' | b'-')
            && rest.as_bytes()[3] == b':'
            && two_digits(&rest[1..3], 23).is_some()
            && two_digits(&rest[4..6], 59).is_some());
    if !offset_ok {
        return Err(invalid());
    }
    Ok(format!(
        "{}-{}{}",
        &date[0..10],
        &date[11..13],
        &date[14..16]
    ))
}

/// The server's clock, in UTC, as `YYYY-MM-DD-HHMM`.
fn now_prefix() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    prefix_of_unix(seconds)
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
pub fn prefix_of_unix(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}-{:02}{:02}",
        of_day / 3600,
        (of_day % 3600) / 60
    )
}

/// Checks a request and turns it into a page. Nothing is written here.
pub fn prepare(request: &NoteRequest) -> Result<PreparedNote> {
    let title = single_line(
        "title",
        request.title.as_deref().unwrap_or(""),
        MAX_TITLE_CHARS,
    )?;
    let body = request.content.as_deref().unwrap_or("");
    if title.is_empty() && body.trim().is_empty() {
        bail!("a note needs a title or some content");
    }
    if request.properties.0.len() > MAX_PROPERTIES {
        bail!("too many properties (limit: {MAX_PROPERTIES})");
    }
    let source = match request.source.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(source) => {
            let plain = source.chars().count() <= MAX_SOURCE_CHARS
                && source
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'));
            if !plain {
                bail!("source must be a short name (letters, digits, spaces, - _ .)");
            }
            Some(source)
        }
    };
    let prefix = match request.date.as_deref() {
        Some(date) => date_prefix(date)?,
        None => now_prefix(),
    };

    let mut content = String::new();
    if !request.properties.0.is_empty() {
        content.push_str("---\n");
        for (key, value) in &request.properties.0 {
            if !is_key_name(key) {
                bail!(
                    "invalid property name {key:?}: lowercase letters, digits, - and _, \
                     {MAX_KEY_NAME_CHARS} characters at most"
                );
            }
            let value = single_line(&format!("property {key}"), value, MAX_VALUE_CHARS)?;
            let _ = writeln!(content, "{key}: {}", yaml_quoted(&value));
        }
        content.push_str("---\n\n");
    }
    if !title.is_empty() {
        let _ = writeln!(content, "# {title}\n");
    }
    let body = body.trim_end();
    if !body.is_empty() {
        content.push_str(body);
        content.push('\n');
    }

    let stem = format!("{prefix}-{}", slug(&title));
    let named = if title.is_empty() {
        stem.clone()
    } else {
        title.clone()
    };
    let reason = match source {
        Some(source) => format!("Note from {source}: {named}"),
        None => format!("Note: {named}"),
    };
    Ok(PreparedNote {
        stem,
        content,
        reason,
    })
}

fn refusal(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": message.into() })),
    )
        .into_response()
}

/// `POST /api/notes`: adds one note. 201 when written, 200 when the very same
/// note was already there (a retry after a lost answer), with its path.
pub async fn receive(State(notes): State<Notes>, headers: HeaderMap, body: Bytes) -> Response {
    if !notes.accepts(&headers) {
        let mut response = refusal(StatusCode::UNAUTHORIZED, "missing or wrong key");
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return response;
    }
    let request: NoteRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => return refusal(StatusCode::BAD_REQUEST, format!("invalid JSON: {error}")),
    };
    let prepared = match prepare(&request) {
        Ok(prepared) => prepared,
        Err(error) => return refusal(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let vault = notes.0.vault.clone();
    let folder = notes.0.folder.clone();
    // Git and the filesystem run off the async runtime.
    let written = tokio::task::spawn_blocking(move || {
        add_note(
            &vault,
            &folder,
            &prepared.stem,
            &prepared.content,
            &prepared.reason,
        )
    })
    .await;
    match written {
        Ok(Ok(note)) => {
            let status = if note.created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            let mut answer = json!({
                "path": note.path,
                "created": note.created,
                "pushed": note.report.pushed,
            });
            if let Some(commit) = &note.report.commit {
                answer["commit"] = json!(commit);
            }
            if !note.report.warnings.is_empty() {
                answer["warnings"] = json!(note.report.warnings);
            }
            (status, [(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response()
        }
        Ok(Err(error)) => refusal(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")),
        Err(error) => refusal(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Through text, as the server receives it: a `Value` would sort the keys.
    fn request(json: serde_json::Value) -> NoteRequest {
        serde_json::from_value(json).unwrap()
    }

    fn request_text(text: &str) -> NoteRequest {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn slugs_are_plain_ascii() {
        assert_eq!(
            slug("Réunion avec Yoann : décision !"),
            "reunion-avec-yoann-decision"
        );
        assert_eq!(slug("  "), "note");
        assert_eq!(slug("Œuvre d'été"), "oeuvre-d-ete");
        assert_eq!(slug(&"a".repeat(100)).len(), MAX_SLUG_CHARS);
    }

    #[test]
    fn the_date_gives_the_file_name_in_its_own_offset() {
        assert_eq!(
            date_prefix("2026-12-02T23:40:00+01:00").unwrap(),
            "2026-12-02-2340"
        );
        assert_eq!(
            date_prefix("2026-12-02T23:40:59.123Z").unwrap(),
            "2026-12-02-2340"
        );
        for bad in [
            "2026-12-02",
            "2026-13-02T23:40:00Z",
            "2026-12-02T23:40:00",
            "x".repeat(25).as_str(),
            "2026-12-02T24:00:00Z",
        ] {
            assert!(date_prefix(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unix_time_to_civil_date() {
        assert_eq!(prefix_of_unix(0), "1970-01-01-0000");
        // 2026-12-02T22:40:00Z
        assert_eq!(prefix_of_unix(1_796_251_200), "2026-12-02-2240");
        assert_eq!(prefix_of_unix(951_782_400), "2000-02-29-0000");
    }

    #[test]
    fn a_note_becomes_front_matter_title_and_text() {
        let note = prepare(&request_text(
            r#"{"title": "Réunion \"Yoann\"", "content": "Texte\n\nsuite\n\n",
                "date": "2026-12-02T23:40:00+01:00",
                "properties": {"type": "note", "source": "dodash",
                               "cree": "2026-12-02T23:40:00+01:00"},
                "source": "dodash"}"#,
        ))
        .unwrap();
        assert_eq!(note.stem, "2026-12-02-2340-reunion-yoann");
        assert_eq!(
            note.content,
            "---\ntype: \"note\"\nsource: \"dodash\"\ncree: \"2026-12-02T23:40:00+01:00\"\n---\n\n\
             # Réunion \"Yoann\"\n\nTexte\n\nsuite\n"
        );
        assert_eq!(note.reason, "Note from dodash: Réunion \"Yoann\"");
    }

    #[test]
    fn properties_keep_their_order() {
        let note = prepare(&request_text(
            r#"{"content": "x", "date": "2026-12-02T23:40:00Z",
                "properties": {"zeta": "1", "alpha": "2"}}"#,
        ))
        .unwrap();
        assert!(
            note.content
                .starts_with("---\nzeta: \"1\"\nalpha: \"2\"\n---\n"),
            "{}",
            note.content
        );
        assert_eq!(note.stem, "2026-12-02-2340-note");
        assert_eq!(note.reason, "Note: 2026-12-02-2340-note");
    }

    #[test]
    fn invalid_notes_are_refused() {
        let cases = [
            json!({}),
            json!({"title": " ", "content": "  \n"}),
            json!({"title": "two\nlines", "content": "x"}),
            json!({"content": "x", "properties": {"Bad Key": "x"}}),
            json!({"content": "x", "properties": {"k": "two\nlines"}}),
            json!({"content": "x", "source": "a/b"}),
            json!({"content": "x", "date": "yesterday"}),
        ];
        for case in cases {
            assert!(prepare(&request(case.clone())).is_err(), "{case}");
        }
        assert!(
            serde_json::from_value::<NoteRequest>(json!({"content": "x", "path": "/etc"})).is_err()
        );
        assert!(serde_json::from_value::<NoteRequest>(
            json!({"content": "x", "properties": {"k": 1}})
        )
        .is_err());
    }

    #[test]
    fn short_keys_are_refused() {
        assert!(check_key("short").is_err());
        assert!(check_key(&"k".repeat(32)).is_ok());
        assert!(check_key(&format!("{} x", "k".repeat(32))).is_err());
    }
}
