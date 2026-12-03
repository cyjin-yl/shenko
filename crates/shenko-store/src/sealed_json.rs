//! Field reads of large sealed JSON objects without building their whole DOM.
//!
//! A sealed S0 input plan carries its request payload, and an inline image in
//! that payload is a JSON array with one number per byte. Parsing the plan into
//! a `serde_json::Value` turns every image byte into a separate tree node
//! (about 12x the sealed size), although the readers below only need a few
//! identity fields. They still parse and syntax-check the whole document; the
//! members they do not name are skipped without being materialized.

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// Parse `bytes` as one JSON document and keep only the members named by
/// `paths`, each a `/`-separated chain of object keys such as `step_id` or
/// `context/source`. A named member is kept whole, exactly as
/// `serde_json::from_slice::<Value>` would produce it, under the same parent
/// keys, so `get` and `pointer` on the result answer as they would on the full
/// value. Objects on the way to a named member keep only the selected keys; a
/// non-object found there reads as `null`. Trailing data is rejected as
/// `from_slice` does.
pub fn select_fields(bytes: &[u8], paths: &[&str]) -> serde_json::Result<Value> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = Selection { paths }.deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

struct Selection<'a, 'p> {
    paths: &'a [&'p str],
}

impl<'de> DeserializeSeed<'de> for Selection<'_, '_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Selection<'_, '_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> { Ok(Value::Null) }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Value::Null)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut selected = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if self.paths.contains(&key.as_str()) {
                let value = map.next_value::<Value>()?;
                selected.insert(key, value);
                continue;
            }
            let nested: Vec<&str> = self.paths.iter()
                .filter_map(|path| path.strip_prefix(key.as_str())?.strip_prefix('/'))
                .collect();
            if nested.is_empty() {
                map.next_value::<IgnoredAny>()?;
            } else {
                let value = map.next_value_seed(Selection { paths: &nested })?;
                selected.insert(key, value);
            }
        }
        Ok(Value::Object(selected))
    }
}
