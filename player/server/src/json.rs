//! Wire conventions shared by the manager and native clients.
use serde::{Deserialize, Serialize};
pub use serde_json::{Map, Value};
use std::io::Write;

#[macro_export]
macro_rules! jobj {
    ($($k:expr => $v:expr),* $(,)?) => {{
        let mut map = $crate::json::Map::new();
        $(map.insert($k.to_string(), $crate::json::Value::from($v));)*
        $crate::json::Value::Object(map)
    }};
}

pub fn to_value<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or_default()
}

pub fn from_value<'a, T: Deserialize<'a>>(v: &'a Value) -> Result<T, String> {
    T::deserialize(v).map_err(|e| e.to_string())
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

pub trait JsonExt {
    fn obj() -> Value {
        Value::Object(Map::new())
    }
    fn push(&mut self, k: &str, v: impl Into<Value>);
    fn push_nonempty(&mut self, k: &str, v: &str) {
        if !v.is_empty() {
            self.push(k, v)
        }
    }
    fn push_some<T: Into<Value>>(&mut self, k: &str, v: Option<T>) {
        if let Some(x) = v {
            self.push(k, x)
        }
    }
    fn remove(&mut self, k: &str);
    fn arr(&self) -> &[Value];
    fn s(&self, k: &str) -> &str;
    fn n(&self, k: &str) -> f64;
    fn to_json(&self) -> String;
}

impl JsonExt for Value {
    fn push(&mut self, k: &str, v: impl Into<Value>) {
        if let Some(m) = self.as_object_mut() {
            m.insert(k.to_owned(), v.into());
        }
    }
    fn remove(&mut self, k: &str) {
        if let Some(m) = self.as_object_mut() {
            m.shift_remove(k);
        }
    }
    fn arr(&self) -> &[Value] {
        self.as_array().map(Vec::as_slice).unwrap_or_default()
    }
    fn s(&self, k: &str) -> &str {
        self[k].as_str().unwrap_or_default()
    }
    fn n(&self, k: &str) -> f64 {
        self[k].as_f64().unwrap_or_default()
    }
    fn to_json(&self) -> String {
        encode(self)
    }
}

// Keep integral floats compact and strings safe inside HTML script tags.
struct Wire;
impl serde_json::ser::Formatter for Wire {
    fn write_f64<W: Write + ?Sized>(&mut self, w: &mut W, n: f64) -> std::io::Result<()> {
        write!(w, "{n}")
    }
    fn write_string_fragment<W: Write + ?Sized>(
        &mut self,
        w: &mut W,
        mut s: &str,
    ) -> std::io::Result<()> {
        while let Some(i) = s.find(['<', '>', '&', '\u{2028}', '\u{2029}']) {
            w.write_all(&s.as_bytes()[..i])?;
            let c = s[i..].chars().next().unwrap();
            write!(w, "\\u{:04x}", c as u32)?;
            s = &s[i + c.len_utf8()..];
        }
        w.write_all(s.as_bytes())
    }
}
pub(crate) fn encode(v: &impl Serialize) -> String {
    let mut out = Vec::new();
    v.serialize(&mut serde_json::Serializer::with_formatter(&mut out, Wire))
        .expect("JSON value");
    String::from_utf8(out).unwrap()
}
pub fn parse(s: &str) -> Result<Value, String> {
    serde_json::from_str(s).map_err(|e| e.to_string())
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
        let mut expected = v.clone();
        expected["d"]["e"] = Value::from(-2500);
        assert_eq!(parse(&v.to_json()).unwrap(), expected);
        assert_eq!(
            parse("9007199254740993").unwrap().to_json(),
            "9007199254740993"
        );
        assert_eq!(Value::from(1733150000.125).to_json(), "1733150000.125");
        assert_eq!(Value::from(5.0).to_json(), "5");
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
