//! Every difference between the attributes the server sent the engine and
//! the ones the engine reports it launched with (M21).

use std::fmt::Write as _;

use serde_json::Value;

const MAX_LINES: usize = 40;
const MAX_BYTES: usize = 200;

/// One line per differing value, nested objects and arrays included.
pub fn differences(sent: &Value, launched: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let mut total = 0;
    walk("", sent, launched, &mut |path, sent, launched| {
        total += 1;
        if total <= MAX_LINES {
            lines.push(line(path, sent, launched));
        }
    });
    if total > MAX_LINES {
        let more = total - (MAX_LINES - 1);
        lines.truncate(MAX_LINES - 1);
        lines.push(format!("and {more} more"));
    }
    lines
}

fn walk(
    path: &str,
    sent: &Value,
    launched: &Value,
    push: &mut impl FnMut(&str, Option<&Value>, Option<&Value>),
) {
    match (sent, launched) {
        (Value::Object(left), Value::Object(right)) => {
            let mut keys: Vec<&String> = left.keys().chain(right.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (left.get(key), right.get(key)) {
                    (Some(left), Some(right)) => walk(&child, left, right, push),
                    (left, right) => push(&child, left, right),
                }
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            for index in 0..left.len().max(right.len()) {
                let child = format!("{path}[{index}]");
                match (left.get(index), right.get(index)) {
                    (Some(left), Some(right)) => walk(&child, left, right, push),
                    (left, right) => push(&child, left, right),
                }
            }
        }
        // `JSON.stringify` writes whole floats as integers, while the
        // server's `serde_json` keeps `1` and `1.0` distinct.
        (Value::Number(left), Value::Number(right)) => {
            if left.as_f64() != right.as_f64() {
                push(path, Some(sent), Some(launched));
            }
        }
        _ => {
            if sent != launched {
                push(path, Some(sent), Some(launched));
            }
        }
    }
}

fn line(path: &str, sent: Option<&Value>, launched: Option<&Value>) -> String {
    format!(
        "{path}: sent {}, engine {}",
        display(sent),
        display(launched)
    )
}

fn display(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return "absent".to_string();
    };
    let mut out = Bounded(String::new(), false);
    let _ = write!(out, "{value}");
    out.0
}
struct Bounded(String, bool);
impl std::fmt::Write for Bounded {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if !self.1 {
            let room = MAX_BYTES.saturating_sub(self.0.len());
            if s.len() <= room {
                self.0.push_str(s);
            } else {
                let end = s.floor_char_boundary(room);
                self.0.push_str(&s[..end]);
                self.0.push_str("...");
                self.1 = true;
            }
        }
        Ok(())
    }
}
