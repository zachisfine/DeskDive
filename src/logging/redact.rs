//! Defense in depth for reviewed, structural events. Runs on the sink thread.
use std::{collections::BTreeMap, fmt, io::Write};

use serde::Serialize;

use super::{
    LogFormat,
    record::{LINE_BYTES, Record, Value, timestamp},
};
use crate::config::SECRET_PREFIXES;

const REDACTED: &str = "[redacted]";
const QUERY: &[&str] = &[
    "key",
    "api_key",
    "access_token",
    "token",
    "id_token",
    "refresh_token",
    "sig",
    "signature",
    "password",
    "secret",
    "code",
];
const HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
    "api-key",
    "xi-api-key",
    "x-goog-api-key",
];

fn strip_urls(mut s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    while let Some((prefix, rest)) = s.split_once("://") {
        out.push_str(prefix);
        out.push_str("://");
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
            .unwrap_or(rest.len());
        let url = &rest[..end];
        let public = url.split(['?', '#']).next().unwrap_or_default();
        let (authority, path) = public.split_at(public.find('/').unwrap_or(public.len()));
        out.push_str(authority.rsplit('@').next().unwrap_or_default());
        out.push_str(path);
        s = &rest[end..];
    }
    out.push_str(s);
    out
}

fn separator(c: char) -> bool {
    matches!(c, '/' | '\\')
}

fn strip_home<'a>(s: &'a str, home: &str) -> Option<&'a str> {
    if home.is_empty() {
        return None;
    }
    let drive = home.as_bytes().get(1) == Some(&b':');
    let mut n = 0;
    for b in home.bytes() {
        let a = *s.as_bytes().get(n)?;
        if separator(a as char) && separator(b as char) {
            // Windows Debug paths have doubled backslashes.
            if drive && s.as_bytes()[n..].starts_with(b"\\\\") {
                n += 1;
            }
        } else if a != b && !(drive && a.eq_ignore_ascii_case(&b)) {
            return None;
        }
        n += 1;
    }
    let rest = s.get(n..)?;
    rest.chars()
        .next()
        .is_none_or(|c| {
            separator(c)
                || c.is_whitespace()
                || matches!(c, '"' | '\'' | ')' | ']' | '}' | ',' | ';')
        })
        .then_some(rest)
}

fn token_end(s: &str) -> usize {
    s.find(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '&' | '#'
                    | '?'
                    | '"'
                    | '\''
                    | '`'
                    | '<'
                    | '>'
                    | ','
                    | ';'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
            )
    })
    .unwrap_or(s.len())
}

fn skip_value(s: &str) -> &str {
    if let Some(quote @ ('"' | '\'' | '`')) = s.chars().next() {
        return s[1..].split_once(quote).map_or("", |(_, rest)| rest);
    }
    let end = s
        .find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | ','))
        .unwrap_or(s.len());
    &s[end..]
}

fn scrub(s: &str, home: &str) -> String {
    let source = strip_urls(s);
    let lower = source.to_ascii_lowercase();
    let mut rest = source.as_str();
    let mut clean = String::with_capacity(rest.len());
    while let Some(c) = rest.chars().next() {
        let i = source.len() - rest.len();
        let previous = source[..i].chars().next_back();
        let boundary = !previous.is_some_and(|p| p.is_alphanumeric() || p == '_');
        if boundary
            && (!previous.is_some_and(separator) || lower[..i].ends_with("file://"))
            && let Some(tail) = strip_home(rest, home)
        {
            clean.push('~');
            rest = tail;
            continue;
        }
        if boundary && c.is_ascii_alphabetic() {
            let token = &lower[i..];
            if SECRET_PREFIXES.iter().any(|p| token.starts_with(p))
                || rest.starts_with("hf_")
                || (token.starts_with("akia") && !token.starts_with("akia_"))
            {
                clean.push_str(REDACTED);
                rest = &rest[token_end(rest)..];
                continue;
            }
            let n = token
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count();
            let key = &token[..n];
            let after = &rest[n..];
            if key == "bearer" && after.starts_with(char::is_whitespace) {
                clean.push_str(REDACTED);
                rest = skip_value(after.trim_start());
                continue;
            }
            let header = HEADERS.contains(&key);
            let assignment = after.trim_start_matches(['"', '\'']).trim_start();
            if (header || QUERY.contains(&key)) && assignment.starts_with(['=', ':']) {
                let value = &assignment[1..];
                clean.push_str(&rest[..n]);
                clean.push(assignment.as_bytes()[0] as char);
                clean.push_str(REDACTED);
                // Header values may include spaces, several cookies or auth parameters.
                rest = if header {
                    &value[value.find(['\r', '\n']).unwrap_or(value.len())..]
                } else if value
                    .trim_start()
                    .get(..7)
                    .is_some_and(|v| v.eq_ignore_ascii_case("bearer "))
                {
                    skip_value(value.trim_start()[7..].trim_start())
                } else {
                    skip_value(value.trim_start())
                };
                continue;
            }
        }
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            clean.extend(c.escape_default());
        } else {
            clean.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    clean
}

#[derive(Serialize)]
struct Line {
    timestamp: String,
    level: &'static str,
    target: String,
    name: String,
    fields: BTreeMap<String, Value<String>>,
}

impl fmt::Display for Value<String> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signed(n) => n.fmt(f),
            Self::Unsigned(n) => n.fmt(f),
            Self::Bool(b) => b.fmt(f),
            Self::Float(n) => n.fmt(f),
            Self::Text(s) => f.write_str(s),
            Self::Marker(s) => f.write_str(s),
        }
    }
}

impl Line {
    fn encode(&self, format: LogFormat, buf: &mut Vec<u8>) {
        buf.clear();
        match format {
            LogFormat::Jsonl => serde_json::to_writer(&mut *buf, self).expect("scalar fields"),
            LogFormat::Text => {
                write!(
                    buf,
                    "{} {} {} {}",
                    self.timestamp, self.level, self.target, self.name
                )
                .unwrap();
                for (key, value) in &self.fields {
                    write!(buf, " {key}={value}").unwrap();
                }
            }
        }
        buf.push(b'\n');
    }
}

/// Return complete frames only. Encoding may expand a field severalfold.
pub(super) fn render(record: &Record, format: LogFormat, home: &str) -> (Vec<u8>, u64) {
    let metadata = |s: &str| {
        if s.len() > 256 {
            return "[oversize]".to_owned();
        }
        let value = scrub(s, home);
        if value.len() > 512 {
            "[oversize]".to_owned()
        } else {
            value
        }
    };
    let mut line = Line {
        timestamp: timestamp(record.time),
        level: record.level.as_str(),
        target: metadata(record.target),
        name: metadata(record.name),
        fields: BTreeMap::new(),
    };
    for (key, value) in record.fields.iter() {
        let lower = key.to_ascii_lowercase();
        let sensitive = HEADERS.contains(&lower.as_str())
            || (QUERY.contains(&lower.as_str())
                && (lower != "code" || matches!(value, Value::Text(_))));
        let value = if sensitive {
            Value::Marker(REDACTED)
        } else {
            value.map_text(|s| scrub(s, home))
        };
        line.fields.insert(scrub(key, home), value);
    }

    let mut buf = Vec::with_capacity(256);
    let mut omitted = 0;
    loop {
        line.encode(format, &mut buf);
        if buf.len() <= LINE_BYTES {
            return (buf, omitted);
        }
        // Metadata alone is bounded. Discard whole fields before re-encoding.
        line.fields.pop_last();
        omitted += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::record::capture;

    #[test]
    fn url_userinfo_query_and_fragment_never_leave_the_worker() {
        let urls = "send https://user:canary@host.test:8443/route?custom=canary#canary and wss://canary@[::1]/live#canary";
        assert_eq!(
            scrub(urls, ""),
            "send https://host.test:8443/route and wss://[::1]/live"
        );
        assert_eq!(scrub("https://host.test?q=canary", ""), "https://host.test");
        assert_eq!(
            scrub("https://host.test/path/sk-canary", ""),
            "https://host.test/path/[redacted]"
        );
    }

    #[test]
    fn query_keys_and_header_values_at_boundaries() {
        for key in [
            "Key",
            "API_KEY",
            "access_Token",
            "TOKEN",
            "ID_TOKEN",
            "refresh_token",
            "sig",
            "Signature",
            "password",
            "secret",
            "code",
        ] {
            for input in [
                format!("?{key}=canary&token_count=12"),
                format!("{{\"{key}\": \"a canary\"}}"),
                format!("({key} \r\n = canary)"),
                format!("{key}=Bearer canary"),
            ] {
                let text = scrub(&input, "");
                assert!(text.contains(REDACTED), "{text}");
                assert!(!text.contains("canary"), "{text}");
                assert!(!text.contains(char::is_control), "{text}");
            }
        }
        for header in [
            "Authorization",
            "Proxy-Authorization",
            "cookie",
            "X-API-Key",
            "api-key",
            "XI-API-KEY",
            "x-goog-api-key",
        ] {
            let s = scrub(
                &format!("{header}: Basic canary; name=canary\r\nstatus=403"),
                "",
            );
            assert!(!s.contains("canary"), "{s}");
            assert!(s.contains("status=403"));
        }
    }

    #[test]
    fn credential_families_do_not_destroy_legitimate_diagnostics() {
        for prefix in [
            "sk-",
            "pk-",
            "rk-",
            "SK_LIVE_",
            "sk_test_",
            "ghp_",
            "gho_",
            "github_pat_",
            "AIza",
            "AKIA",
            "xoxb-",
            "xoxp-",
            "xoxa-",
            "xoxr-",
            "xoxs-",
            "glpat-",
            "hf_",
            "eyJ",
            "BEARER ",
            "Bearer\t",
        ] {
            let s = scrub(&format!("id=({prefix}canary.jwt+/=) status=429"), "");
            assert!(!s.contains("canary"), "{s}");
            assert!(s.contains("status=429"));
        }
        let keep = "token_count=3 keyboard=1 authorization_required=true 123e4567-e89b-12d3-a456-426614174000 HTTP 503 os_error=5 (os error 32) task-id mykey=hi";
        assert_eq!(scrub(keep, ""), keep);
        let env = "HF_TOKEN OPENAI_API_KEY AKIA_FOO";
        assert_eq!(scrub(env, ""), env);
    }

    #[test]
    fn home_replacement_matches_only_path_components() {
        assert_eq!(
            scrub("file:///home/alex/test", "/home/alex"),
            "file://~/test"
        );
        assert_eq!(
            scrub(r"C:\\Users\\Alex\\Desktop", r"C:\Users\Alex"),
            r"~\\Desktop"
        );
        assert_eq!(
            scrub(
                "path=/home/alex/log /home/alex2/log /tmp/home/alex/log",
                "/home/alex"
            ),
            "path=~/log /home/alex2/log /tmp/home/alex/log"
        );
        assert_eq!(scrub("'/home/张三' /home/张三", "/home/张三"), "'~' ~");
        assert_eq!(
            scrub(
                r"C:\Users\Alex\Desktop c:/Users/Alex/file C:\Users\Alexa",
                r"C:\Users\Alex"
            ),
            r"~\Desktop ~/file C:\Users\Alexa"
        );
    }

    #[test]
    fn both_encodings_are_one_line_and_contain_no_terminal_controls() {
        let mut hostile = String::from("a\r\nb\0\x1b[31mCSI\x1b]0;OSC\x07\u{0085}\u{2028}\u{2029}");
        hostile.extend(('\0'..='\u{9f}').filter(|c| c.is_control()));
        let record = capture(|| {
            tracing::warn!(
                authorization = "canary",
                token = "canary",
                code = 503u64,
                token_count = 11,
                detail = hostile.as_str(),
                "status unchanged"
            )
        });
        for format in [LogFormat::Text, LogFormat::Jsonl] {
            let (buf, _) = render(&record, format, "");
            let line = str::from_utf8(&buf).unwrap();
            let body = line.strip_suffix('\n').unwrap();
            assert!(!body.contains(char::is_control));
            assert!(!body.contains(['\u{2028}', '\u{2029}']));
            assert!(!body.contains("canary"));
            assert!(body.contains("status unchanged"));
            if format == LogFormat::Jsonl {
                let decoded: serde_json::Value = serde_json::from_str(body).unwrap();
                assert_eq!(decoded["fields"]["code"], 503);
                assert_eq!(decoded["fields"]["token_count"], 11);
                assert!(
                    !decoded["fields"]["detail"]
                        .as_str()
                        .unwrap()
                        .contains(char::is_control)
                );
            } else {
                assert!(body.contains("token_count=11"));
                assert!(body.contains("code=503"));
            }
        }
    }
}
