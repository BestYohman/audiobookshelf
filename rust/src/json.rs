//! Short access to JSON values. Records of the database and bodies of requests are JSON objects here,
//! with the same names as in the original, so that web pages and phone apps see no difference.
use serde_json::{Map, Value};

pub type Obj = Map<String, Value>;

static NULL: Value = Value::Null;

pub trait J {
    /// The value under a key, or null
    fn g(&self, key: &str) -> &Value;
    fn s(&self, key: &str) -> &str {
        self.g(key).as_str().unwrap_or("")
    }
    fn str(&self, key: &str) -> String {
        self.s(key).to_string()
    }
    /// Text that is not empty
    fn opt(&self, key: &str) -> Option<&str> {
        self.g(key).as_str().filter(|v| !v.is_empty())
    }
    fn i(&self, key: &str) -> i64 {
        to_f64(self.g(key)).unwrap_or(0.0) as i64
    }
    fn f(&self, key: &str) -> f64 {
        to_f64(self.g(key)).unwrap_or(0.0)
    }
    /// True for everything that JavaScript sees as true
    fn b(&self, key: &str) -> bool {
        truthy(self.g(key))
    }
    fn arr(&self, key: &str) -> &[Value] {
        self.g(key).as_array().map(Vec::as_slice).unwrap_or(&[])
    }
    fn strings(&self, key: &str) -> Vec<String> {
        self.arr(key).iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
    }
    fn has(&self, key: &str) -> bool {
        !self.g(key).is_null()
    }
}

impl J for Value {
    fn g(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&NULL)
    }
}
impl J for Obj {
    fn g(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&NULL)
    }
}

/// Numbers and numbers in text
pub fn to_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if !s.trim().is_empty() => s.trim().parse().ok().filter(|v: &f64| v.is_finite()),
        Value::Bool(b) => Some(*b as i64 as f64),
        _ => None,
    }
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// A whole number without ".0", like JavaScript writes it
pub fn num(value: f64) -> Value {
    if !value.is_finite() {
        Value::Null
    } else if value.fract() == 0.0 && value.abs() < 9e15 {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

pub fn obj(value: Value) -> Obj {
    match value {
        Value::Object(map) => map,
        _ => Obj::new(),
    }
}

/// All items are text, as most lists in requests have to be
pub fn is_string_list(value: &Value) -> bool {
    value.as_array().is_some_and(|a| a.iter().all(Value::is_string))
}

/// Equal when written out. 1 and 1.0 are the same number.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w))),
        _ => a == b,
    }
}
