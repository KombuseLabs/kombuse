//! JSONC normalization preserves byte positions for serde's diagnostics.
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use std::fmt;

use crate::definition::Diagnostic;

pub(crate) fn parse(text: &str, source: &str) -> Result<Value, Diagnostic> {
    let mut bytes = text.as_bytes().to_vec();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i = string_end(&bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                    bytes[i] = b' ';
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let start = i;
                bytes[i] = b' ';
                bytes[i + 1] = b' ';
                i += 2;
                while i + 1 < bytes.len() && &bytes[i..i + 2] != b"*/" {
                    if !matches!(bytes[i], b'\n' | b'\r') {
                        bytes[i] = b' ';
                    }
                    i += 1;
                }
                if i + 1 >= bytes.len() {
                    let mut error = Diagnostic::new("syntax", source, "unterminated block comment");
                    error.line = Some(
                        text.as_bytes()[..start]
                            .iter()
                            .filter(|&&b| b == b'\n')
                            .count()
                            + 1,
                    );
                    error.column = Some(start - text[..start].rfind('\n').map_or(0, |n| n + 1) + 1);
                    return Err(error);
                }
                bytes[i] = b' ';
                bytes[i + 1] = b' ';
                i += 2;
            }
            _ => i += 1,
        }
    }
    // Remove only a comma after a value, never `{,}`, `[,]` or a second comma.
    i = 0;
    let mut previous = None;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            i = string_end(&bytes, i);
            previous = Some(b'"');
            continue;
        }
        if bytes[i] == b',' {
            let next = bytes[i + 1..]
                .iter()
                .copied()
                .find(|b| !b.is_ascii_whitespace());
            if matches!(next, Some(b'}' | b']'))
                && previous.is_some_and(|b| !matches!(b, b'[' | b'{' | b',' | b':'))
            {
                bytes[i] = b' ';
            }
            previous = Some(b',');
        } else if !bytes[i].is_ascii_whitespace() {
            previous = Some(bytes[i]);
        }
        i += 1;
    }
    let mut de = serde_json::Deserializer::from_slice(&bytes);
    let result = Unique::deserialize(&mut de).and_then(|value| {
        de.end()?;
        Ok(value.0)
    });
    result.map_err(|err| {
        let mut error = Diagnostic::new("syntax", source, err.to_string());
        error.line = Some(err.line());
        error.column = Some(err.column());
        error
    })
}

fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Replace the `customizations.kai.extends` array literal in JSONC text while preserving comments.
pub(crate) fn replace_extends_array(text: &str, new_parents: &[String]) -> Option<String> {
    let bytes = text.as_bytes();
    let (start, end) = find_extends_array_span(bytes)?;
    let replacement = serde_json::to_string(new_parents).ok()?;
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(&text[..start]);
    out.push_str(&replacement);
    out.push_str(&text[end..]);
    Some(out)
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> Option<usize> {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                i += 1;
            }
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && &bytes[i..i + 2] != b"*/" {
                i += 1;
            }
            if i + 1 >= bytes.len() {
                return None;
            }
            i += 2;
        } else {
            return Some(i);
        }
    }
    Some(i)
}

fn skip_value(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = skip_ws_and_comments(bytes, start)?;
    if i >= bytes.len() {
        return None;
    }
    match bytes[i] {
        b'"' => Some(string_end(bytes, i)),
        b'{' | b'[' => {
            let mut depth = 0usize;
            while i < bytes.len() {
                i = skip_ws_and_comments(bytes, i)?;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'"' => i = string_end(bytes, i),
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        _ => {
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b',' | b'}' | b']' | b'/')
            {
                i += 1;
            }
            Some(i)
        }
    }
}

fn find_object_field(bytes: &[u8], obj_start: usize, target_key: &str) -> Option<(usize, usize)> {
    let mut i = skip_ws_and_comments(bytes, obj_start)?;
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws_and_comments(bytes, i)?;
        if bytes.get(i) == Some(&b'}') {
            return None;
        }
        if bytes.get(i) == Some(&b',') {
            i += 1;
            continue;
        }
        if bytes.get(i) != Some(&b'"') {
            return None;
        }
        let key_end = string_end(bytes, i);
        let key: String = serde_json::from_slice(&bytes[i..key_end]).ok()?;
        i = skip_ws_and_comments(bytes, key_end)?;
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        let val_start = skip_ws_and_comments(bytes, i + 1)?;
        let val_end = skip_value(bytes, val_start)?;
        if key == target_key {
            return Some((val_start, val_end));
        }
        i = val_end;
    }
}

fn find_extends_array_span(bytes: &[u8]) -> Option<(usize, usize)> {
    let root_start = skip_ws_and_comments(bytes, 0)?;
    let (cust_start, _) = find_object_field(bytes, root_start, "customizations")?;
    let (ns_start, _) = find_object_field(bytes, cust_start, crate::definition::wire::NAMESPACE)
        .or_else(|| {
            find_object_field(bytes, cust_start, crate::definition::wire::LEGACY_NAMESPACE)
        })?;
    let (ext_start, ext_end) = find_object_field(bytes, ns_start, "extends")?;
    if bytes.get(ext_start) == Some(&b'[') {
        Some((ext_start, ext_end))
    } else {
        None
    }
}

struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueVisitor)
    }
}
struct UniqueVisitor;
impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value without duplicate keys")
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Unique, E> {
        Ok(Unique(Value::Bool(v)))
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Unique, E> {
        Ok(Unique(v.into()))
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Unique, E> {
        Ok(Unique(v.into()))
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Unique, E> {
        serde_json::Number::from_f64(v)
            .map(|n| Unique(Value::Number(n)))
            .ok_or_else(|| E::custom("non-finite number"))
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Unique, E> {
        Ok(Unique(Value::String(v.into())))
    }
    fn visit_string<E: de::Error>(self, v: String) -> Result<Unique, E> {
        Ok(Unique(Value::String(v)))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
        let mut out = Vec::new();
        while let Some(value) = seq.next_element::<Unique>()? {
            out.push(value.0);
        }
        Ok(Unique(Value::Array(out)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(de::Error::custom("duplicate object key"));
            }
            out.insert(key, map.next_value::<Unique>()?.0);
        }
        Ok(Unique(Value::Object(out)))
    }
}
