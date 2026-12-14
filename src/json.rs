use std::collections::BTreeMap;
use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    /// As written: an identifier may not fit in a float.
    Number(String),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(map) => map.get(key),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            JsonValue::Number(n) => n
                .parse::<f64>()
                .ok()
                .filter(|n| *n >= 0.0 && n.fract() == 0.0)
                .map(|n| n as u64),
            _ => None,
        }
    }
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

const MAX_JSON_DEPTH: usize = 64;

pub fn parse_json(input: &str) -> Option<JsonValue> {
    let chars: Vec<char> = input.chars().collect();
    let mut pos = 0;
    let val = parse_value(&chars, &mut pos, 0)?;
    skip_ws(&chars, &mut pos);
    if pos == chars.len() {
        Some(val)
    } else {
        None
    }
}

/// The value of a member of the top-level object, exactly as `input` writes it.
pub fn raw_member(input: &str, name: &str) -> Option<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut found = None;
    let mut pos = 0;
    skip_ws(&chars, &mut pos);
    if chars.get(pos) != Some(&'{') {
        return None;
    }
    while matches!(chars.get(pos), Some('{' | ',')) {
        pos += 1;
        skip_ws(&chars, &mut pos);
        let key = parse_string(&chars, &mut pos)?;
        skip_ws(&chars, &mut pos);
        pos += 1;
        skip_ws(&chars, &mut pos);
        let start = pos;
        parse_value(&chars, &mut pos, 1)?;
        if key == name {
            found = Some(chars[start..pos].iter().collect());
        }
        skip_ws(&chars, &mut pos);
    }
    found
}

fn skip_ws(chars: &[char], pos: &mut usize) {
    while *pos < chars.len() && chars[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_value(chars: &[char], pos: &mut usize, depth: usize) -> Option<JsonValue> {
    if depth > MAX_JSON_DEPTH {
        return None;
    }
    skip_ws(chars, pos);
    let ch = *chars.get(*pos)?;
    match ch {
        '"' => parse_string(chars, pos).map(JsonValue::Str),
        '{' => {
            *pos += 1;
            skip_ws(chars, pos);
            let mut map = BTreeMap::new();
            if chars.get(*pos) == Some(&'}') {
                *pos += 1;
                return Some(JsonValue::Object(map));
            }
            loop {
                skip_ws(chars, pos);
                let key = parse_string(chars, pos)?;
                skip_ws(chars, pos);
                if *chars.get(*pos)? != ':' {
                    return None;
                }
                *pos += 1;
                let val = parse_value(chars, pos, depth + 1)?;
                map.insert(key, val);
                skip_ws(chars, pos);
                match chars.get(*pos)? {
                    ',' => *pos += 1,
                    '}' => {
                        *pos += 1;
                        return Some(JsonValue::Object(map));
                    }
                    _ => return None,
                }
            }
        }
        '[' => {
            *pos += 1;
            skip_ws(chars, pos);
            let mut items = Vec::new();
            if chars.get(*pos) == Some(&']') {
                *pos += 1;
                return Some(JsonValue::Array(items));
            }
            loop {
                items.push(parse_value(chars, pos, depth + 1)?);
                skip_ws(chars, pos);
                match chars.get(*pos)? {
                    ',' => *pos += 1,
                    ']' => {
                        *pos += 1;
                        return Some(JsonValue::Array(items));
                    }
                    _ => return None,
                }
            }
        }
        't' => {
            if chars.get(*pos..*pos + 4)? == ['t', 'r', 'u', 'e'] {
                *pos += 4;
                Some(JsonValue::Bool(true))
            } else {
                None
            }
        }
        'f' => {
            if chars.get(*pos..*pos + 5)? == ['f', 'a', 'l', 's', 'e'] {
                *pos += 5;
                Some(JsonValue::Bool(false))
            } else {
                None
            }
        }
        'n' => {
            if chars.get(*pos..*pos + 4)? == ['n', 'u', 'l', 'l'] {
                *pos += 4;
                Some(JsonValue::Null)
            } else {
                None
            }
        }
        c if c == '-' || c.is_ascii_digit() => parse_number(chars, pos),
        _ => None,
    }
}

fn parse_string(chars: &[char], pos: &mut usize) -> Option<String> {
    if *chars.get(*pos)? != '"' {
        return None;
    }
    *pos += 1;
    let mut out = String::new();
    while *pos < chars.len() {
        let c = chars[*pos];
        *pos += 1;
        if c == '"' {
            return Some(out);
        }
        if c == '\\' {
            let esc = *chars.get(*pos)?;
            *pos += 1;
            match esc {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000c}'),
                'u' => {
                    let hex: String = chars.get(*pos..*pos + 4)?.iter().collect();
                    *pos += 4;
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    if (0xD800..=0xDBFF).contains(&code)
                        && chars.get(*pos..*pos + 2) == Some(&['\\', 'u'])
                    {
                        let low_hex: String = chars.get(*pos + 2..*pos + 6)?.iter().collect();
                        if let Ok(low) = u32::from_str_radix(&low_hex, 16) {
                            if (0xDC00..=0xDFFF).contains(&low) {
                                *pos += 6;
                                let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                out.push(char::from_u32(combined).unwrap_or('\u{FFFD}'));
                                continue;
                            }
                        }
                    }
                    out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                }
                _ => return None,
            }
        } else if c < ' ' {
            return None;
        } else {
            out.push(c);
        }
    }
    None
}

fn parse_number(chars: &[char], pos: &mut usize) -> Option<JsonValue> {
    let start = *pos;
    let digits = |pos: &mut usize| {
        let from = *pos;
        while chars.get(*pos).is_some_and(char::is_ascii_digit) {
            *pos += 1;
        }
        *pos - from
    };
    if chars.get(*pos) == Some(&'-') {
        *pos += 1;
    }
    let leading_zero = chars.get(*pos) == Some(&'0');
    let whole = digits(pos);
    if whole == 0 || (leading_zero && whole > 1) {
        return None;
    }
    if chars.get(*pos) == Some(&'.') {
        *pos += 1;
        if digits(pos) == 0 {
            return None;
        }
    }
    if matches!(chars.get(*pos), Some('e' | 'E')) {
        *pos += 1;
        if matches!(chars.get(*pos), Some('+' | '-')) {
            *pos += 1;
        }
        if digits(pos) == 0 {
            return None;
        }
    }
    Some(JsonValue::Number(chars[start..*pos].iter().collect()))
}
