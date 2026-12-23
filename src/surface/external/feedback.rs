use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

use super::{MAX_FEEDBACK_BYTES, MAX_FEEDBACK_FIELDS, StateSummary};

/// Include field names, escaping and delimiters in the feedback budget.
pub fn validate_summary(summary: &StateSummary) -> Result<(), &'static str> {
    if summary.len() > MAX_FEEDBACK_FIELDS {
        return Err("too many feedback fields");
    }
    let mut bytes = [0; MAX_FEEDBACK_BYTES];
    serde_json::to_writer(&mut bytes[..], summary).map_err(|_| "feedback exceeds 4 KiB")?;
    rmp_serde::encode::write_named(&mut &mut bytes[..], summary)
        .map_err(|_| "feedback exceeds 4 KiB")
}

pub(super) fn serialize<S: Serializer>(
    value: &Option<StateSummary>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if let Some(summary) = value {
        validate_summary(summary).map_err(ser::Error::custom)?;
    }
    value.serialize(serializer)
}

// Keep StateSummary's public map API while enforcing the wire bound before
// duplicate fields can be collapsed or a large map accumulated.
struct Feedback(StateSummary);

impl<'de> Deserialize<'de> for Feedback {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> de::Visitor<'de> for Fields {
            type Value = Feedback;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bounded map of scalar feedback fields")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Feedback, A::Error> {
                let mut fields = StateSummary::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.len() == MAX_FEEDBACK_FIELDS || fields.contains_key(&key) {
                        return Err(de::Error::custom("excess or duplicate feedback field"));
                    }
                    fields.insert(key, map.next_value()?);
                }
                validate_summary(&fields).map_err(de::Error::custom)?;
                Ok(Feedback(fields))
            }
        }
        deserializer.deserialize_map(Fields)
    }
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<StateSummary>, D::Error> {
    Ok(Option::<Feedback>::deserialize(deserializer)?.map(|v| v.0))
}
