//! Schema 1 keeps 64-bit identifiers exact in JSON and numeric in MessagePack.
use std::{fmt::Display, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

pub fn serialize<T: Display + Serialize, S: Serializer>(
    value: &T,
    ser: S,
) -> Result<S::Ok, S::Error> {
    if ser.is_human_readable() {
        ser.collect_str(value)
    } else {
        value.serialize(ser)
    }
}

pub fn deserialize<'de, T, D>(de: D) -> Result<T, D::Error>
where
    T: FromStr + Deserialize<'de>,
    T::Err: Display,
    D: Deserializer<'de>,
{
    if de.is_human_readable() {
        String::deserialize(de)?.parse().map_err(D::Error::custom)
    } else {
        T::deserialize(de)
    }
}

pub mod optional {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Option<u64>, ser: S) -> Result<S::Ok, S::Error> {
        if ser.is_human_readable() {
            value.map(|id| id.to_string()).serialize(ser)
        } else {
            value.serialize(ser)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<u64>, D::Error> {
        if de.is_human_readable() {
            Option::<String>::deserialize(de)?
                .map(|id| id.parse().map_err(D::Error::custom))
                .transpose()
        } else {
            Option::<u64>::deserialize(de)
        }
    }
}
