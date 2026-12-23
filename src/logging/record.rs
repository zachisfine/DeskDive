//! No heap-backed values cross the producer/worker boundary.
use std::{
    fmt::{self, Write},
    hash::{BuildHasher, RandomState},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tracing::{
    Event, Level,
    field::{Field, Visit},
};

const FIELD_BYTES: usize = 256;
const SLOTS: usize = 12;
pub(super) const LINE_BYTES: usize = 4096;

pub(super) struct Record {
    pub time: SystemTime,
    pub level: Level,
    pub target: &'static str,
    pub name: &'static str,
    pub fields: Fields,
}

// Include the slots, text backing store, metadata pointers and padding in the bound.
const _: () = assert!(size_of::<Record>() <= 1024);

impl Record {
    pub fn capture(event: &Event<'_>) -> Self {
        let meta = event.metadata();
        let mut record = Self {
            time: SystemTime::now(),
            level: *meta.level(),
            target: meta.target(),
            name: meta.name(),
            fields: Fields::default(),
        };
        event.record(&mut record.fields);
        record
    }

    pub fn summary(name: &'static str, count: u64) -> Self {
        let mut fields = Fields::default();
        fields.put("count", Value::Unsigned(count.into()));
        Self {
            time: SystemTime::now(),
            level: Level::WARN,
            target: "deskdive::logging",
            name,
            fields,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub(super) enum Value<T> {
    Signed(i128),
    Unsigned(u128),
    Float(f64),
    Bool(bool),
    Text(T),
    Marker(&'static str),
}

impl<T> Value<T> {
    pub fn map_text<U>(self, f: impl FnOnce(T) -> U) -> Value<U> {
        match self {
            Self::Signed(n) => Value::Signed(n),
            Self::Unsigned(n) => Value::Unsigned(n),
            Self::Float(n) => Value::Float(n),
            Self::Bool(b) => Value::Bool(b),
            Self::Text(t) => Value::Text(f(t)),
            Self::Marker(m) => Value::Marker(m),
        }
    }
}

type Slot = (&'static str, Value<(u16, u16)>);

pub(super) struct Fields {
    slots: [Slot; SLOTS],
    text: [u8; 352],
    used: u16,
    len: u16,
    pub omitted: u32,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            slots: [("", Value::Bool(false)); SLOTS],
            text: [0; 352],
            used: 0,
            len: 0,
            omitted: 0,
        }
    }
}

impl Fields {
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, Value<&str>)> {
        self.slots[..self.len as usize]
            .iter()
            .map(|&(name, value)| {
                (
                    name,
                    value.map_text(|(start, end)| {
                        str::from_utf8(&self.text[start as usize..end as usize])
                            .expect("copied UTF-8")
                    }),
                )
            })
    }

    // Event fields take precedence over identically named fields on enclosing spans.
    pub fn inherit(&mut self, outer: &Self) {
        for (key, value) in outer.iter() {
            if !self.slots[..self.len as usize]
                .iter()
                .any(|(name, _)| *name == key)
            {
                self.put(key, value);
            }
        }
    }

    fn put(&mut self, key: &'static str, value: Value<&str>) {
        let index = self.slots[..self.len as usize]
            .iter()
            .position(|(name, _)| *name == key)
            .unwrap_or(self.len as usize);
        if index == SLOTS || key.len() > FIELD_BYTES {
            // A marker has already been counted at its source.
            self.omitted += u32::from(!matches!(value, Value::Marker(_)));
            return;
        }
        let stored = match value {
            Value::Text(text) => {
                let start = self.used as usize;
                let mut n = text.len().min(FIELD_BYTES);
                while !text.is_char_boundary(n) {
                    n -= 1;
                }
                // Cutting a URL before '@' can turn private userinfo into an apparent host.
                let partial_url = n < text.len() && text[..n].contains("://");
                if start + n > self.text.len() || partial_url {
                    self.omitted += 1;
                    Value::Marker("[oversize]")
                } else {
                    self.omitted += u32::from(n < text.len());
                    self.text[start..start + n].copy_from_slice(&text.as_bytes()[..n]);
                    self.used += n as u16;
                    Value::Text((start as u16, self.used))
                }
            }
            _ => value.map_text(|_| unreachable!()),
        };
        self.slots[index] = (key, stored);
        self.len = self.len.max(index as u16 + 1);
    }

    fn omit(&mut self, field: &Field, marker: &'static str) {
        self.omitted += 1;
        self.put(field.name(), Value::Marker(marker));
    }
}

impl Visit for Fields {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_i128(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_u128(field, value.into());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.put(field.name(), Value::Signed(value));
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.put(field.name(), Value::Unsigned(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if value.is_finite() {
            self.put(field.name(), Value::Float(value));
        } else {
            self.omit(field, "[non-finite]");
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field.name(), Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field.name(), Value::Text(value));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let mut buf = DebugBuffer {
            bytes: [0; FIELD_BYTES],
            len: 0,
            overflow: false,
        };
        if write!(buf, "{value:?}").is_err() || buf.overflow {
            self.omit(field, "[oversize]");
        } else {
            self.record_str(
                field,
                str::from_utf8(&buf.bytes[..buf.len]).expect("formatted UTF-8"),
            );
        }
    }

    fn record_error(&mut self, field: &Field, _: &(dyn std::error::Error + 'static)) {
        self.omit(field, "[error]");
    }

    fn record_bytes(&mut self, field: &Field, _: &[u8]) {
        self.omit(field, "[bytes]");
    }
}

struct DebugBuffer {
    bytes: [u8; FIELD_BYTES],
    len: usize,
    overflow: bool,
}

impl Write for DebugBuffer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() > self.bytes.len() - self.len {
            self.overflow = true;
            return Err(fmt::Error);
        }
        self.bytes[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

pub(super) fn timestamp(time: SystemTime) -> String {
    let elapsed = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = elapsed.as_secs();
    let (year, month, day) = crate::utc::civil_date(seconds / 86400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        elapsed.subsec_millis()
    )
}

/// Mint once per session and carry the resulting tag on related events.
pub(crate) fn session_tag() -> String {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
    format!(
        "{:016x}",
        KEY.hash_one(NEXT_SESSION.fetch_add(1, Ordering::Relaxed))
    )
}

#[cfg(test)]
pub(super) fn capture(emit: impl FnOnce()) -> Record {
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::{
        Layer, Registry,
        layer::{Context, SubscriberExt},
    };

    struct Capture(Arc<Mutex<Option<Record>>>);

    impl Layer<Registry> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, Registry>) {
            *self.0.lock().unwrap() = Some(Record::capture(event));
        }
    }

    let slot = Arc::new(Mutex::new(None));
    let subscriber = tracing_subscriber::registry().with(Capture(slot.clone()));
    tracing::subscriber::with_default(subscriber, emit);
    slot.lock().unwrap().take().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::{LogFormat, redact::render};

    #[test]
    fn scalar_types_and_extremes_survive_without_debug_formatting() {
        let record = capture(|| {
            tracing::info!(
                i = i64::MIN,
                u = u64::MAX,
                big = u128::MAX,
                small = i128::MIN,
                fraction = 0.125f64,
                yes = true,
                nan = f64::NAN,
                inf = f64::INFINITY
            )
        });
        assert_eq!(record.fields.omitted, 2);
        assert_eq!(
            record.fields.iter().collect::<Vec<_>>(),
            vec![
                ("i", Value::Signed(i64::MIN.into())),
                ("u", Value::Unsigned(u64::MAX.into())),
                ("big", Value::Unsigned(u128::MAX)),
                ("small", Value::Signed(i128::MIN)),
                ("fraction", Value::Float(0.125)),
                ("yes", Value::Bool(true)),
                ("nan", Value::Marker("[non-finite]")),
                ("inf", Value::Marker("[non-finite]")),
            ]
        );
        let (json, omitted) = render(&record, LogFormat::Jsonl, "");
        assert_eq!(omitted, 0);
        let json = String::from_utf8(json).unwrap();
        assert!(json.contains(&format!("\"big\":{}", u128::MAX)));
        assert!(json.contains(&format!("\"small\":{}", i128::MIN)));
        assert!(json.contains("\"yes\":true"));
    }

    #[test]
    fn debug_overflow_bytes_and_error_chains_are_omitted_in_full() {
        struct Oversize;
        impl fmt::Debug for Oversize {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("canary")?;
                // Even a formatter which ignores the error cannot leak the prefix.
                let _ = f.write_str(&"x".repeat(251));
                Ok(())
            }
        }
        let error = std::io::Error::other("canary");
        let record = capture(|| {
            tracing::warn!(
                kind = ?std::io::ErrorKind::NotFound, debug = ?Oversize,
                error = &error as &(dyn std::error::Error + 'static), data = &b"canary"[..]
            )
        });
        assert_eq!(record.fields.omitted, 3);
        assert_eq!(
            record.fields.iter().collect::<Vec<_>>(),
            vec![
                ("kind", Value::Text("NotFound")),
                ("debug", Value::Marker("[oversize]")),
                ("error", Value::Marker("[error]")),
                ("data", Value::Marker("[bytes]")),
            ]
        );
        assert!(
            !String::from_utf8(render(&record, LogFormat::Text, "").0)
                .unwrap()
                .contains("canary")
        );
    }

    #[test]
    fn truncation_respects_utf8_and_total_payload_budget() {
        let text = "漢".repeat(86);
        let record = capture(|| tracing::info!(first = text.as_str(), second = text.as_str()));
        assert!(size_of_val(&record) <= 1024);
        assert_eq!(record.fields.omitted, 2);
        assert_eq!(
            record.fields.iter().next().unwrap().1,
            Value::Text(&text[..255])
        );
        assert_eq!(
            record.fields.iter().last().unwrap().1,
            Value::Marker("[oversize]")
        );
        let wide = capture(|| {
            tracing::info!(
                a = 1,
                b = 2,
                c = 3,
                d = 4,
                e = 5,
                f = 6,
                g = 7,
                h = 8,
                i = 9,
                j = 10,
                k = 11,
                l = 12,
                m = 13,
                n = 14
            )
        });
        assert_eq!(wide.fields.iter().count(), SLOTS);
        assert_eq!(wide.fields.omitted, 2);

        let url = format!("https://private:{}@host.test/path", "x".repeat(256));
        let record = capture(|| tracing::info!(url = url.as_str()));
        assert_eq!(
            record.fields.iter().next().unwrap().1,
            Value::Marker("[oversize]")
        );
        assert_eq!(record.fields.omitted, 1);
    }

    #[test]
    fn expansion_drops_whole_fields_and_never_splits_json() {
        let mut record = Record::summary("large", 1);
        let keys: [&'static [u8]; 4] = [&[1; 256], &[2; 256], &[3; 256], &[4; 256]];
        for key in keys {
            record
                .fields
                .put(str::from_utf8(key).unwrap(), Value::Text("diagnostic"));
        }
        for format in [LogFormat::Text, LogFormat::Jsonl] {
            let (line, removed) = render(&record, format, "");
            assert!(removed > 0);
            assert!(line.len() <= LINE_BYTES);
            assert!(line.ends_with(b"\n"));
            if format == LogFormat::Jsonl {
                serde_json::from_slice::<serde_json::Value>(&line).unwrap();
            }
        }
    }

    #[test]
    fn iso_utc_milliseconds_and_compact_per_session_tags() {
        use std::time::Duration;
        let time = UNIX_EPOCH + Duration::new(20809 * 86400 + 5 * 3600 + 22 * 60 + 17, 384_999_999);
        assert_eq!(timestamp(time), "2026-12-22T05:22:17.384Z");
        let tag = crate::logging::session_tag();
        assert_ne!(tag, crate::logging::session_tag());
        assert_eq!(tag.len(), 16);
        assert!(tag.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
