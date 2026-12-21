//! JSON value tree backed by `serde_json` for fast spec-compliant parsing and `#[derive(Serialize)]`
//! support across `core-engine`, while preserving key order and HTML-safe string escaping (`<`, `>`, `&`).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt::Write as _;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

/// Builds a `Value::Obj` inline: `jobj! { "ok" => true, "id" => id }`.
#[macro_export]
macro_rules! jobj {
    ($($k:expr => $v:expr),* $(,)?) => {{
        $crate::json::Value::Obj(vec![$(($k.to_string(), $crate::json::Value::from($v))),*])
    }};
}

/// Converts any `serde::Serialize` type into `Value` (preserving field order).
pub fn to_value<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v)
        .map(Value::from_serde)
        .unwrap_or(Value::Null)
}

/// Deserializes any `serde::Deserialize` type from `Value`.
pub fn from_value<T: DeserializeOwned>(v: &Value) -> Result<T, String> {
    serde_json::from_value(v.to_serde()).map_err(|e| e.to_string())
}

pub(crate) fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}
pub(crate) fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
pub(crate) fn is_le_zero_i32(v: &i32) -> bool {
    *v <= 0
}
pub(crate) fn is_le_zero_i64(v: &i64) -> bool {
    *v <= 0
}
pub(crate) fn is_empty_str(s: &str) -> bool {
    s.is_empty()
}
pub(crate) fn is_empty_vec<T>(v: &[T]) -> bool {
    v.is_empty()
}

impl Value {
    pub fn obj() -> Value {
        Value::Obj(Vec::new())
    }

    /// The member `k` of an object (the last one, as Go's decoder keeps).
    pub fn get(&self, k: &str) -> Option<&Value> {
        match self {
            Value::Obj(m) => m.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Sets `k`, replacing it where it is or adding it at the end.
    pub fn set(&mut self, k: &str, v: impl Into<Value>) {
        if let Value::Obj(m) = self {
            let v = v.into();
            match m.iter_mut().find(|(n, _)| n == k) {
                Some(e) => e.1 = v,
                None => m.push((k.to_string(), v)),
            }
        }
    }

    /// Adds `k` with no check for an earlier one (building a fresh object).
    pub fn push(&mut self, k: &str, v: impl Into<Value>) {
        if let Value::Obj(m) = self {
            m.push((k.to_string(), v.into()));
        }
    }

    /// Adds `k` only when `v` is non-empty.
    pub fn push_nonempty(&mut self, k: &str, v: &str) {
        if !v.is_empty() {
            self.push(k, v);
        }
    }

    /// Adds `k` only when `v` is `Some`.
    pub fn push_some<T: Into<Value>>(&mut self, k: &str, v: Option<T>) {
        if let Some(x) = v {
            self.push(k, x);
        }
    }

    pub fn remove(&mut self, k: &str) {
        if let Value::Obj(m) = self {
            m.retain(|(n, _)| n != k);
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn num(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn arr(&self) -> &[Value] {
        match self {
            Value::Arr(a) => a,
            _ => &[],
        }
    }

    pub fn members(&self) -> &[(String, Value)] {
        match self {
            Value::Obj(m) => m,
            _ => &[],
        }
    }

    /// A string member, "" when missing.
    pub fn s(&self, k: &str) -> &str {
        self.get(k).and_then(Value::str).unwrap_or("")
    }

    /// A number member, 0 when missing.
    pub fn n(&self, k: &str) -> f64 {
        self.get(k).and_then(Value::num).unwrap_or(0.0)
    }

    pub fn to_json(&self) -> String {
        let mut out = String::new();
        write(&mut out, self);
        out
    }

    fn from_serde(v: serde_json::Value) -> Value {
        match v {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(b),
            serde_json::Value::Number(n) => Value::Num(n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => Value::Str(s),
            serde_json::Value::Array(a) => {
                Value::Arr(a.into_iter().map(Self::from_serde).collect())
            }
            serde_json::Value::Object(m) => Value::Obj(
                m.into_iter()
                    .map(|(k, v)| (k, Self::from_serde(v)))
                    .collect(),
            ),
        }
    }

    fn to_serde(&self) -> serde_json::Value {
        match self {
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => serde_json::Value::Bool(*b),
            Value::Num(n) => {
                if !n.is_finite() {
                    serde_json::Value::Null
                } else if n.fract() == 0.0 && *n >= i64::MIN as f64 && *n <= i64::MAX as f64 {
                    serde_json::Value::from(*n as i64)
                } else {
                    serde_json::Number::from_f64(*n)
                        .map_or(serde_json::Value::Null, serde_json::Value::Number)
                }
            }
            Value::Str(s) => serde_json::Value::String(s.clone()),
            Value::Arr(a) => serde_json::Value::Array(a.iter().map(Self::to_serde).collect()),
            Value::Obj(m) => {
                let mut map = serde_json::Map::with_capacity(m.len());
                for (k, v) in m {
                    map.insert(k.clone(), v.to_serde());
                }
                serde_json::Value::Object(map)
            }
        }
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.to_serde().serialize(s)
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(d).map(Self::from_serde)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::Str(s.to_string())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::Str(s)
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}
impl From<f64> for Value {
    fn from(n: f64) -> Value {
        Value::Num(n)
    }
}
impl From<i64> for Value {
    fn from(n: i64) -> Value {
        Value::Num(n as f64)
    }
}
impl From<u64> for Value {
    fn from(n: u64) -> Value {
        Value::Num(n as f64)
    }
}
impl From<i32> for Value {
    fn from(n: i32) -> Value {
        Value::Num(n as f64)
    }
}
impl From<u32> for Value {
    fn from(n: u32) -> Value {
        Value::Num(n as f64)
    }
}
impl From<u16> for Value {
    fn from(n: u16) -> Value {
        Value::Num(n as f64)
    }
}
impl From<usize> for Value {
    fn from(n: usize) -> Value {
        Value::Num(n as f64)
    }
}
impl From<Vec<Value>> for Value {
    fn from(a: Vec<Value>) -> Value {
        Value::Arr(a)
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(o: Option<T>) -> Value {
        o.map_or(Value::Null, Into::into)
    }
}

fn write(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Num(n) if !n.is_finite() => out.push_str("null"),
        Value::Num(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Str(s) => quote(out, s),
        Value::Arr(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(out, x);
            }
            out.push(']');
        }
        Value::Obj(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                quote(out, k);
                out.push(':');
                write(out, x);
            }
            out.push('}');
        }
    }
}

fn quote(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // HTML-safe escapes so a page can embed the JSON directly in `<script>`.
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Parses one JSON document via `serde_json`.
pub fn parse(s: &str) -> Result<Value, String> {
    serde_json::from_str::<serde_json::Value>(s)
        .map(Value::from_serde)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let src = r#"{"a":1,"b":[true,false,null],"c":"x\"y\\z\n","d":{"e":-2.5e3},"f":"é😀"}"#;
        let v = parse(src).unwrap();
        assert_eq!(v.n("a"), 1.0);
        assert_eq!(v.get("d").unwrap().n("e"), -2500.0);
        assert_eq!(v.s("f"), "é😀");
        assert_eq!(parse(&v.to_json()).unwrap(), v);
        assert_eq!(Value::Num(1733150000.125).to_json(), "1733150000.125");
        assert_eq!(Value::Num(5.0).to_json(), "5");
        assert_eq!(Value::from("<&>").to_json(), "\"\\u003c\\u0026\\u003e\"");
    }

    #[test]
    fn refuses_bad_documents() {
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\"}",
            "tru",
            "1 2",
            "\"\u{1}\"",
            "{\"a\":01x}",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(parse(&deep).is_err());
    }
}
