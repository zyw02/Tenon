use super::*;

const MAX_DEPTH: usize = 32;
const SAFE_INT: f64 = 9_007_199_254_740_991.0;

pub(super) fn mask(tag: &str) -> u16 {
    KINDS.iter().position(|k| *k == tag).map_or(0, |i| 1 << i)
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' || !s.is_ascii() {
        return false;
    }
    let (y, m, d) = (&s[..4], &s[5..7], &s[8..]);
    if ![y, m, d].into_iter().all(digits) {
        return false;
    }
    let year = y.parse::<u16>().unwrap();
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let last = match m {
        "02" if leap => 29,
        "02" => 28,
        "04" | "06" | "09" | "11" => 30,
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => 31,
        _ => return false,
    };
    year > 0 && (1..=last).contains(&d.parse::<u8>().unwrap())
}

fn time(s: &str) -> bool {
    let (whole, fraction) = match s.split_once('.') {
        Some((whole, part)) => (whole, part.len() <= 9 && digits(part)),
        None => (s, true),
    };
    if !fraction || whole.len() != 8 || !whole.is_ascii() {
        return false;
    }
    let b = whole.as_bytes();
    let (h, m, s) = (&whole[..2], &whole[3..5], &whole[6..]);
    b[2] == b':'
        && b[5] == b':'
        && [h, m, s].into_iter().all(digits)
        && h < "24"
        && m < "60"
        && s < "60"
}

fn numeric(s: &str, integer: bool) -> bool {
    let unsigned = s.strip_prefix('-').unwrap_or(s);
    let (whole, places) = match unsigned.split_once('.') {
        Some((whole, tail)) if !integer && digits(tail) => (whole, tail.len()),
        Some(_) => return false,
        None => (unsigned, 0),
    };
    whole.len() + places <= 4300
        && digits(whole)
        && (!whole.starts_with('0') || whole == "0")
        && !(integer && s == "-0")
}

fn literal(tag: &str, value: &str) -> bool {
    match tag {
        "uuid" => {
            value.len() == 36
                && value.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
                    }
                })
        }
        "bytes" => STANDARD.decode(value).is_ok(),
        "decimal" | "bigint" => numeric(value, tag == "bigint"),
        "date" => date(value),
        "time" => time(value),
        "instant" | "datetime" => {
            let text = if tag == "instant" {
                value.strip_suffix('Z')
            } else {
                Some(value)
            };
            text.and_then(|s| s.split_once('T'))
                .is_some_and(|(a, b)| date(a) && time(b))
        }
        _ => false,
    }
}

fn exact(v: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match v {
        Value::Number(n) => n
            .as_f64()
            .is_some_and(|n| n.is_finite() && (n.fract() != 0.0 || n.abs() <= SAFE_INT)),
        Value::Array(items) => items.iter().all(|v| exact(v, depth + 1)),
        Value::Object(items) => items.values().all(|v| exact(v, depth + 1)),
        _ => true,
    }
}

// Keys use mathematical equality for ordinary numbers. Big integers and
// decimals are different types and preserve their exact spelling.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Key<'a> {
    Number(u64),
    Bool(bool),
    Text(&'a str, &'a str),
}

fn key(value: &Value) -> Result<Key<'_>, &'static str> {
    let kind = value["type"].as_str().ok_or("missing key type")?;
    let data = &value["value"];
    match (kind, data) {
        ("data", Value::Bool(b)) => Ok(Key::Bool(*b)),
        ("data", Value::Number(n)) => {
            let n = n.as_f64().ok_or("invalid number")?;
            Ok(Key::Number(if n == 0.0 { 0 } else { n.to_bits() }))
        }
        (
            "data" | "bigint" | "decimal" | "uuid" | "date" | "time" | "datetime",
            Value::String(s),
        ) => Ok(Key::Text(kind, s)),
        _ => Err("unsupported map key or set element"),
    }
}

pub(super) fn tree(v: &Value, depth: usize, required: &mut u16) -> Result<(), &'static str> {
    if depth > MAX_DEPTH {
        return Err("wire value too deep");
    }
    let obj = v.as_object().ok_or("expected tagged value")?;
    let tag = v["type"].as_str().ok_or("missing value type")?;
    if tag == "undefined" && depth == 0 && obj.len() == 1 {
        return Ok(());
    }
    let payload = obj.get("value").ok_or("missing value")?;
    if obj.len() != 2 {
        return Err("unexpected tagged field");
    }
    *required |= mask(tag);
    match tag {
        "data" if exact(payload, depth) => (),
        "record" => {
            for field in payload.as_object().ok_or("invalid record")?.values() {
                tree(field, depth + 1, required)?;
            }
        }
        "list" | "map" | "set" => {
            let mut seen = BTreeSet::new();
            for item in payload.as_array().ok_or("invalid collection")? {
                let entry = if tag == "map" {
                    let Some([k, v]) = item.as_array().map(Vec::as_slice) else {
                        return Err("expected map pair");
                    };
                    tree(v, depth + 1, required)?;
                    k
                } else {
                    item
                };
                tree(entry, depth + 1, required)?;
                if tag != "list" && !seen.insert(key(entry)?) {
                    return Err("duplicate map key or set element");
                }
            }
        }
        tag if payload.as_str().is_some_and(|s| literal(tag, s)) => (),
        _ => return Err("invalid or unsupported wire value"),
    }
    Ok(())
}
