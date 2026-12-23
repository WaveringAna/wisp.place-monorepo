//! Redaction at the telemetry boundary, so callers cannot leak credentials by accident.
//! Ports `packages/@wispplace/observability/src/redact.ts`, limits included.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex, RegexBuilder};
use serde_json::{Map, Value};

const REDACTED: &str = "<redacted>";
const TRUNCATED: &str = "<truncated>";
const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 200;
const MAX_COLLECTION_ENTRIES: usize = 50;
/// UTF-16 code units, as in JavaScript.
const MAX_STRING_LENGTH: usize = 4096;
/// Lazy DFA cache per pattern; the default is 2 MiB each.
const DFA_CACHE_BYTES: usize = 128 * 1024;

const SENSITIVE_KEY_NAMES: &[&str] = &[
    "auth",
    "authorization",
    "proxyauthorization",
    "authentication",
    "cookie",
    "cookies",
    "setcookie",
    "password",
    "passwd",
    "pwd",
    "token",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "bearertoken",
    "jwt",
    "secret",
    "secretkey",
    "clientsecret",
    "privatekey",
    "signingkey",
    "encryptionkey",
    "apikey",
    "accesskey",
    "credential",
    "credentials",
    "connectionstring",
    "connectionurl",
    "connectionuri",
    "databaseurl",
    "databaseuri",
    "dburl",
    "dburi",
    "postgresurl",
    "postgresqlurl",
    "redisurl",
    "redissurl",
    "dsn",
    "session",
    "sessiontoken",
    "sessionid",
];
const SENSITIVE_KEY_SUFFIXES: &[&str] = &[
    "authorization",
    "authentication",
    "cookie",
    "password",
    "passwd",
    "credential",
    "token",
    "secret",
    "apikey",
    "accesskey",
    "secretkey",
    "privatekey",
    "signingkey",
    "encryptionkey",
    "clientkey",
    "awskey",
];
const SENSITIVE_QUERY_PARAMETERS: &[&str] = &[
    "code",
    "state",
    "signature",
    "sig",
    "key",
    "session",
    "sid",
    "k",
    "g",
];

/// JavaScript's `\s`, which differs from Rust's by U+FEFF and U+0085.
const SPACE: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";
const SCHEME: &str = r"(?-u:\b)(?i-u:(?:postgres(?:ql)?|rediss?|https?)://)";

/// Compiles `pattern` with `~s` standing for [`SPACE`] inside a character class.
fn compile(pattern: &str) -> Regex {
    RegexBuilder::new(&pattern.replace("~s", SPACE))
        .dfa_size_limit(DFA_CACHE_BYTES)
        .build()
        .expect("redaction pattern compiles")
}

struct Patterns {
    url_start: Regex,
    url_userinfo: Regex,
    url_secret_path: Regex,
    secret_path: Regex,
    private_query: Regex,
    bare_private_query: Regex,
    bare_private_query_end: Regex,
    query: Regex,
    private_token: Regex,
    auth_value: Regex,
    inline_secret: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    url_start: compile(SCHEME),
    url_userinfo: compile(&format!("({SCHEME})[^/?#~s]*@")),
    url_secret_path: compile(r"(?-u:\b)((?i-u:https?)://[^/?#~s]+)/(?i-u:p)/[^/?#~s]+"),
    secret_path: compile(r#"(^|[~s("'=])/p/[^/?#~s]+"#),
    private_query: compile(r"([?&;]|(?i-u:%(?:3f|26|3b)))(?i-u:(k|g)(=|%3d))[^&#~s]*"),
    bare_private_query: compile(r"([?&;]|(?i-u:%(?:3f|26|3b)))(?i-u:(k|g))"),
    bare_private_query_end: compile(r"^(?:[&#;~s]|(?i-u:%(?:26|3b|3f))|$)"),
    query: compile(r"([?&;])([^=&#~s]+)=([^&#~s]*)"),
    private_token: compile(
        r"(^|[^A-Za-z0-9]|(?i-u:%3d))(?i-u:(?:wss|wsh|wsx)(?:_|%5f))[A-Za-z0-9%._-]+",
    ),
    auth_value: compile(r"(?-u:\b)((?i-u:Bearer|Basic))[~s]+[^~s,;]+"),
    inline_secret: compile(
        r#"((?:^|[~s{,;])["']?([A-Za-z_$][A-Za-z0-9_$.-]*)["']?[~s]*[:=][~s]*)(?:(?i-u:Bearer|Basic)[~s]+[^~s,;}\]]+|"(?:\\.|[^"])*"|'(?:\\.|[^'])*'|[^~s,;}\]]+)"#,
    ),
});

fn normalize_key(key: &str) -> String {
    key.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

fn is_sensitive_normalized(key: &str) -> bool {
    SENSITIVE_KEY_NAMES.contains(&key)
        || SENSITIVE_KEY_SUFFIXES
            .iter()
            .any(|suffix| key.ends_with(suffix))
}

fn is_sensitive_key(key: &str) -> bool {
    is_sensitive_normalized(&normalize_key(key))
}

/// `decodeURIComponent`, or `None` where it would throw.
fn decode_component(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let high = char::from(bytes.next()?).to_digit(16)?;
        let low = char::from(bytes.next()?).to_digit(16)?;
        decoded.push((high * 16 + low) as u8);
    }
    String::from_utf8(decoded).ok()
}

fn is_sensitive_query_parameter(name: &str) -> bool {
    let decoded = decode_component(&name.replace('+', " "));
    let normalized = normalize_key(decoded.as_deref().unwrap_or(name));
    SENSITIVE_QUERY_PARAMETERS.contains(&normalized.as_str())
        || normalized.ends_with("signature")
        || is_sensitive_normalized(&normalized)
}

/// The longest prefix of at most `units` UTF-16 code units, or `None` when all of `value` fits.
fn utf16_prefix(value: &str, units: usize) -> Option<&str> {
    if value.len() <= units {
        return None;
    }
    let mut used = 0;
    for (index, c) in value.char_indices() {
        used += c.len_utf16();
        if used > units {
            return Some(&value[..index]);
        }
    }
    None
}

/// Drops a URL the length limit cut before its host ended: its userinfo could no longer be recognised.
fn truncate_unfinished_url(value: &str) -> &str {
    let is_end = |c: char| matches!(c, '/' | '?' | '#' | '@' | '\u{FEFF}') || c.is_whitespace();
    PATTERNS
        .url_start
        .find_iter(value)
        .filter(|start| !value[start.end()..].contains(is_end))
        .last()
        .map_or(value, |start| &value[..start.start()])
}

/// Redacts `?k` and `&g` that carry no value. The pattern crate has no lookahead, so the end is checked here.
fn redact_bare_private_query(value: Cow<'_, str>) -> Cow<'_, str> {
    let mut output = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(found) = PATTERNS.bare_private_query.find_at(&value, from) {
        if PATTERNS
            .bare_private_query_end
            .is_match(&value[found.end()..])
        {
            output.push_str(&value[copied..found.end()]);
            output.push('=');
            output.push_str(REDACTED);
            copied = found.end();
            from = found.end();
        } else {
            // A separator is one ASCII byte, or `%` of an escape.
            from = found.start() + 1;
        }
    }
    if copied == 0 {
        return value;
    }
    output.push_str(&value[copied..]);
    Cow::Owned(output)
}

fn replace<'a>(
    pattern: &Regex,
    value: Cow<'a, str>,
    replacement: impl Fn(&Captures<'_>) -> String,
) -> Cow<'a, str> {
    let replaced =
        match pattern.replace_all(&value, |captures: &Captures<'_>| replacement(captures)) {
            Cow::Borrowed(_) => None,
            Cow::Owned(text) => Some(text),
        };
    replaced.map_or(value, Cow::Owned)
}

fn redact(value: &str) -> Cow<'_, str> {
    // Every pattern needs one of these; single words (outcomes, error kinds) skip all of them.
    let suspicious = |c: char| {
        matches!(
            c,
            '/' | '?' | '&' | ';' | '%' | '_' | ':' | '=' | '\u{FEFF}'
        ) || c.is_whitespace()
    };
    if !value.contains(suspicious) {
        return Cow::Borrowed(value);
    }
    let p = &*PATTERNS;
    let text = Cow::Borrowed(value);
    let text = replace(&p.url_userinfo, text, |c| format!("{}{REDACTED}@", &c[1]));
    let text = replace(&p.url_secret_path, text, |c| {
        format!("{}/p/{REDACTED}", &c[1])
    });
    let text = replace(&p.secret_path, text, |c| format!("{}/p/{REDACTED}", &c[1]));
    let text = replace(&p.private_query, text, |c| {
        format!("{}{}{}{REDACTED}", &c[1], &c[2], &c[3])
    });
    let text = redact_bare_private_query(text);
    let text = replace(&p.query, text, |c| {
        if is_sensitive_query_parameter(&c[2]) {
            format!("{}{}={REDACTED}", &c[1], &c[2])
        } else {
            c[0].to_owned()
        }
    });
    let text = replace(&p.private_token, text, |c| format!("{}{REDACTED}", &c[1]));
    let text = replace(&p.auth_value, text, |c| format!("{} {REDACTED}", &c[1]));
    redact_inline_secrets(text)
}

/// Redacts `key: value` and `key=value` pairs. A harmless pair is searched again from its value, which
/// may hold another: `failed: password=x`. TypeScript skipped the whole pair and logged that password.
fn redact_inline_secrets(value: Cow<'_, str>) -> Cow<'_, str> {
    let mut output = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(captures) = PATTERNS.inline_secret.captures(&value[from..]) {
        let secret = from + captures.get(1).map_or(0, |prefix| prefix.end());
        if !is_sensitive_key(&captures[2]) {
            from = secret;
            continue;
        }
        let quote = match value.as_bytes().get(secret) {
            Some(b'"') => "\"",
            Some(b'\'') => "'",
            _ => "",
        };
        output.push_str(&value[copied..secret]);
        output.push_str(&format!("{quote}{REDACTED}{quote}"));
        from += captures.get_match().end();
        copied = from;
    }
    if copied == 0 {
        return value;
    }
    output.push_str(&value[copied..]);
    Cow::Owned(output)
}

/// Removes credentials from free-form text such as messages and stacks, and bounds its length.
pub fn sanitize_text(value: &str) -> Cow<'_, str> {
    match utf16_prefix(value, MAX_STRING_LENGTH) {
        Some(prefix) => {
            let safe = redact(truncate_unfinished_url(prefix));
            Cow::Owned(format!("{safe}{TRUNCATED}"))
        }
        None => redact(value),
    }
}

/// Redacts and bounds one event's context: at most 200 values, 8 levels and 50 entries a collection.
pub fn sanitize_context(context: Map<String, Value>) -> Map<String, Value> {
    let mut remaining = MAX_NODES - 1;
    sanitize_object(context, &mut remaining, 0)
}

fn sanitize_object(
    input: Map<String, Value>,
    remaining: &mut usize,
    depth: usize,
) -> Map<String, Value> {
    let truncated = input.len() > MAX_COLLECTION_ENTRIES;
    let mut output = Map::new();
    for (key, value) in input.into_iter().take(MAX_COLLECTION_ENTRIES) {
        if *remaining == 0 {
            output.insert("__truncated__".into(), TRUNCATED.into());
            return output;
        }
        let value = if is_sensitive_key(&key) {
            REDACTED.into()
        } else {
            sanitize_value(value, remaining, depth + 1)
        };
        output.insert(sanitize_text(&key).into_owned(), value);
    }
    if truncated {
        output.insert("__truncated__".into(), TRUNCATED.into());
    }
    output
}

fn sanitize_value(value: Value, remaining: &mut usize, depth: usize) -> Value {
    if *remaining == 0 || depth > MAX_DEPTH {
        return TRUNCATED.into();
    }
    *remaining -= 1;
    match value {
        Value::String(text) => match sanitize_text(&text) {
            Cow::Borrowed(_) => Value::String(text),
            Cow::Owned(safe) => Value::String(safe),
        },
        Value::Array(items) => {
            let truncated = items.len() > MAX_COLLECTION_ENTRIES;
            let mut output = Vec::with_capacity(items.len().min(MAX_COLLECTION_ENTRIES + 1));
            for item in items.into_iter().take(MAX_COLLECTION_ENTRIES) {
                if *remaining == 0 {
                    output.push(TRUNCATED.into());
                    break;
                }
                output.push(sanitize_value(item, remaining, depth + 1));
            }
            if truncated {
                output.push(TRUNCATED.into());
            }
            Value::Array(output)
        }
        Value::Object(fields) => Value::Object(sanitize_object(fields, remaining, depth)),
        scalar => scalar,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn text(value: &str) -> String {
        sanitize_text(value).into_owned()
    }

    fn context(value: Value) -> Value {
        let Value::Object(fields) = value else {
            panic!("context must be an object")
        };
        Value::Object(sanitize_context(fields))
    }

    #[test]
    fn redacts_connection_strings_and_authorization_values() {
        let raw = [
            "postgres://fake-user:MARKER@db.example.test/wisp?password=MARKER",
            "postgresql://fake-user:MARKER@db.example.test/wisp?token=MARKER",
            "redis://fake-user:MARKER@cache.example.test/0",
            "rediss://fake-user:MARKER@cache.example.test/0",
            "http://fake-user:MARKER@api.example.test/v1",
            "HTTPS://fake-user:MAR@KER:MARKER@api.example.test/v1?access_token=MARKER",
            "Bearer MARKER",
            "basic MARKER",
        ]
        .join(" | ");
        let safe = text(&raw);
        assert!(!safe.contains("MARKER") && !safe.contains("KER"), "{safe}");
        assert!(
            safe.starts_with("postgres://<redacted>@db.example.test/wisp?password=<redacted> | ")
        );
        assert!(
            safe.ends_with("Bearer <redacted> | basic <redacted>"),
            "{safe}"
        );
    }

    #[test]
    fn redacts_private_link_credentials_in_urls_and_paths() {
        assert_eq!(
            text("https://private.example.test/open?k=wss_MARKER&did=did:plc:abc"),
            "https://private.example.test/open?k=<redacted>&did=did:plc:abc"
        );
        assert_eq!(
            text("/open?first=one&g=wsh_MARKER&last=two"),
            "/open?first=one&g=<redacted>&last=two"
        );
        assert_eq!(
            text("/open?next=one%26k%3Dwss_MARKER%26last%3Dtwo"),
            "/open?next=one%26k%3D<redacted>"
        );
        assert!(!text("/open?k%3Dwss_MARKER&last=two").contains("MARKER"));
        assert_eq!(text("/open?k"), "/open?k=<redacted>");
        assert_eq!(text("/open?g&last=two"), "/open?g=<redacted>&last=two");
        assert_eq!(text("/open?kind&k"), "/open?kind&k=<redacted>");
        assert_eq!(text("/p/MARKER/page"), "/p/<redacted>/page");
        assert_eq!(text("GET /p/MARKER"), "GET /p/<redacted>");
        assert_eq!(
            text("https://a.test/p/MARKER?x=1"),
            "https://a.test/p/<redacted>?x=1"
        );
        assert_eq!(text("token wsx_MARKER."), "token <redacted>");
    }

    #[test]
    fn keeps_ordinary_text() {
        for ordinary in [
            "ordinary k and g text; k=value, g=value, /k/path",
            "[Leader] Won leadership",
            "did:plc:exampledid123/3kexample-rkey",
            "/sites/did:plc:exampledid123/assets/index.html?page=2",
            "recovered",
            "",
        ] {
            assert_eq!(text(ordinary), ordinary);
        }
    }

    #[test]
    fn redacts_inline_assignments_and_keeps_their_quotes() {
        assert_eq!(
            text(r#"{"SECRET_KEY":"MARKER"}"#),
            r#"{"SECRET_KEY":"<redacted>"}"#
        );
        assert_eq!(
            text("password = 'MARK ER', next=1"),
            "password = '<redacted>', next=1"
        );
        for leaked_by_typescript in [
            "caused by: password=MARKER refused",
            "error:password=MARKER",
            r#"{"detail":"token=MARKER"}"#,
        ] {
            assert!(
                !text(leaked_by_typescript).contains("MARKER"),
                "{leaked_by_typescript}"
            );
        }
        assert_eq!(text("failed: apiKey=MARKER"), "failed: apiKey=<redacted>");
    }

    #[test]
    fn malformed_query_names_are_judged_undecoded() {
        assert_eq!(text("/x?%zztoken=MARKER"), "/x?%zztoken=<redacted>");
        assert_eq!(
            text("/x?access%5Ftoken=MARKER"),
            "/x?access%5Ftoken=<redacted>"
        );
    }

    #[test]
    fn bounds_length_in_utf16_units_without_leaving_half_a_url() {
        let long = "é".repeat(5000);
        assert_eq!(text(&long), format!("{}<truncated>", "é".repeat(4096)));
        assert_eq!(text(&"é".repeat(4096)), "é".repeat(4096));
        // An astral character that straddles the limit is dropped whole.
        let astral = format!("{}😀tail", "a".repeat(4095));
        assert_eq!(text(&astral), format!("{}<truncated>", "a".repeat(4095)));

        let cut = format!(
            "{} postgres://user:MARKER{}@host/db",
            "a".repeat(4060),
            "x".repeat(100)
        );
        assert_eq!(text(&cut), format!("{} <truncated>", "a".repeat(4060)));
    }

    #[test]
    fn redacts_sensitive_context_keys_at_any_depth() {
        let safe = context(json!({
            "PASSWORD": "MARKER",
            "Cookie": "session=MARKER",
            "connectionString": "postgres://u:MARKER@db/wisp",
            "nested": { "refresh-token": ["MARKER"], "tokens": 3 },
            "did": "did:plc:exampledid123",
        }));
        assert_eq!(
            safe,
            json!({
                "PASSWORD": "<redacted>",
                "Cookie": "<redacted>",
                "connectionString": "<redacted>",
                "nested": { "refresh-token": "<redacted>", "tokens": 3 },
                "did": "did:plc:exampledid123",
            })
        );
    }

    #[test]
    fn bounds_depth_entries_and_total_values() {
        let mut deep = json!({ "token": "MARKER" });
        for _ in 0..12 {
            deep = json!({ "next": deep });
        }
        let safe = context(json!({ "deep": deep, "many": (0..60).collect::<Vec<_>>() }));
        assert!(safe.to_string().contains("<truncated>") && !safe.to_string().contains("MARKER"));
        let many = safe["many"].as_array().unwrap();
        assert_eq!(many.len(), 51);
        assert_eq!(many[50], "<truncated>");

        let wide: Map<String, Value> = (0..60).map(|i| (format!("f{i}"), i.into())).collect();
        let safe = sanitize_context(wide);
        assert_eq!(safe.len(), 51);
        assert_eq!(safe["__truncated__"], "<truncated>");

        let rows: Vec<Vec<u32>> = vec![(0..50).collect(); 10];
        let safe = context(json!({ "rows": rows, "last": 1 }));
        assert_eq!(safe["__truncated__"], "<truncated>");
        assert!(safe.get("last").is_none());
    }
}
