//! The small CBOR subset WebAuthn uses (RFC 8949): definite-length unsigned
//! and negative integers, byte and text strings, arrays, maps and the simple
//! values. Indefinite lengths, tags, floats and arguments not in their
//! shortest form are refused: an authenticator encodes its attestation object
//! and COSE key in canonical CBOR, which has none of them (WebAuthn §6.5,
//! CTAP2 canonical encoding). Map key order is not checked.

use anyhow::{bail, Result};

/// Nesting deeper than this is refused (a COSE key is two levels deep).
const MAX_DEPTH: usize = 8;
/// More items than this in one array or map is refused.
const MAX_ITEMS: u64 = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
    Bool(bool),
    Null,
}

impl Value {
    /// The value at integer key `k` of a map.
    pub fn get_int(&self, k: i128) -> Option<&Value> {
        match self {
            Value::Map(m) => m.iter().find(|(key, _)| *key == Value::Int(k)).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The value at text key `k` of a map.
    pub fn get_text(&self, k: &str) -> Option<&Value> {
        match self {
            Value::Map(m) => m.iter().find(|(key, _)| matches!(key, Value::Text(t) if t == k)).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i128> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Value::Text(t) => Some(t),
            _ => None,
        }
    }
}

/// Decode one item from the start of `buf`; returns it and the bytes it
/// took. Trailing bytes are the caller's (the authenticator data carries
/// extensions after the credential key).
pub fn decode(buf: &[u8]) -> Result<(Value, usize)> {
    let mut pos = 0;
    let v = item(buf, &mut pos, 0)?;
    Ok((v, pos))
}

/// Decode `buf`, which must hold exactly one item.
pub fn decode_all(buf: &[u8]) -> Result<Value> {
    let (v, n) = decode(buf)?;
    if n != buf.len() {
        bail!("{} bytes follow the CBOR item", buf.len() - n);
    }
    Ok(v)
}

fn take<'a>(buf: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = pos.checked_add(n).filter(|e| *e <= buf.len());
    let Some(end) = end else { bail!("the CBOR item is cut short") };
    let s = &buf[*pos..end];
    *pos = end;
    Ok(s)
}

/// An argument in its shortest form only (canonical CBOR, review L6): a
/// value that fits a shorter head is refused.
fn argument(buf: &[u8], pos: &mut usize, info: u8) -> Result<u64> {
    let (v, min) = match info {
        0..=23 => return Ok(info as u64),
        24 => (take(buf, pos, 1)?[0] as u64, 24),
        25 => (u16::from_be_bytes(take(buf, pos, 2)?.try_into()?) as u64, 0x100),
        26 => (u32::from_be_bytes(take(buf, pos, 4)?.try_into()?) as u64, 0x1_0000),
        27 => (u64::from_be_bytes(take(buf, pos, 8)?.try_into()?), 0x1_0000_0000),
        _ => bail!("indefinite or reserved CBOR length"),
    };
    if v < min {
        bail!("CBOR argument {v} is not in its shortest form");
    }
    Ok(v)
}

fn item(buf: &[u8], pos: &mut usize, depth: usize) -> Result<Value> {
    if depth > MAX_DEPTH {
        bail!("CBOR nested too deeply");
    }
    let head = take(buf, pos, 1)?[0];
    let (major, info) = (head >> 5, head & 0x1f);
    if major == 7 {
        return match info {
            20 => Ok(Value::Bool(false)),
            21 => Ok(Value::Bool(true)),
            22 => Ok(Value::Null),
            _ => bail!("unsupported CBOR simple value or float"),
        };
    }
    let arg = argument(buf, pos, info)?;
    match major {
        0 => Ok(Value::Int(arg as i128)),
        1 => Ok(Value::Int(-1 - arg as i128)),
        2 => Ok(Value::Bytes(take(buf, pos, usize::try_from(arg)?)?.to_vec())),
        3 => Ok(Value::Text(String::from_utf8(take(buf, pos, usize::try_from(arg)?)?.to_vec())?)),
        4 => {
            if arg > MAX_ITEMS {
                bail!("CBOR array too long");
            }
            (0..arg).map(|_| item(buf, pos, depth + 1)).collect::<Result<Vec<_>>>().map(Value::Array)
        }
        5 => {
            if arg > MAX_ITEMS {
                bail!("CBOR map too long");
            }
            let mut m = Vec::with_capacity(arg as usize);
            for _ in 0..arg {
                let k = item(buf, pos, depth + 1)?;
                let v = item(buf, pos, depth + 1)?;
                if m.iter().any(|(key, _)| *key == k) {
                    bail!("duplicate CBOR map key");
                }
                m.push((k, v));
            }
            Ok(Value::Map(m))
        }
        _ => bail!("CBOR tags are not supported"),
    }
}

/// Encode `v` (definite lengths, the shortest argument). Used by the
/// software authenticator of the tests.
pub fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    put(&mut out, v);
    out
}

fn head(out: &mut Vec<u8>, major: u8, arg: u64) {
    let m = major << 5;
    match arg {
        0..=23 => out.push(m | arg as u8),
        24..=0xff => out.extend([m | 24, arg as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend((arg as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend((arg as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend(arg.to_be_bytes());
        }
    }
}

fn put(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Int(i) if *i >= 0 => head(out, 0, *i as u64),
        Value::Int(i) => head(out, 1, (-1 - *i) as u64),
        Value::Bytes(b) => {
            head(out, 2, b.len() as u64);
            out.extend(b);
        }
        Value::Text(t) => {
            head(out, 3, t.len() as u64);
            out.extend(t.as_bytes());
        }
        Value::Array(a) => {
            head(out, 4, a.len() as u64);
            a.iter().for_each(|x| put(out, x));
        }
        Value::Map(m) => {
            head(out, 5, m.len() as u64);
            for (k, x) in m {
                put(out, k);
                put(out, x);
            }
        }
        Value::Bool(false) => out.push(0xf4),
        Value::Bool(true) => out.push(0xf5),
        Value::Null => out.push(0xf6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_reports_the_bytes_taken() {
        let v = Value::Map(vec![
            (Value::Int(1), Value::Int(2)),
            (Value::Int(-1), Value::Int(1)),
            (Value::Int(-2), Value::Bytes(vec![7; 32])),
            (Value::Text("fmt".into()), Value::Text("none".into())),
            (Value::Int(300), Value::Array(vec![Value::Bool(true), Value::Null, Value::Int(-70000)])),
        ]);
        let mut bytes = encode(&v);
        let n = bytes.len();
        bytes.extend([0xa0]);
        let (back, used) = decode(&bytes).unwrap();
        assert_eq!(back, v);
        assert_eq!(used, n);
        assert!(decode_all(&bytes).is_err(), "a trailing byte is refused by decode_all");
        assert_eq!(back.get_int(-2).and_then(Value::as_bytes).map(<[u8]>::len), Some(32));
        assert_eq!(back.get_text("fmt").and_then(Value::as_text), Some("none"));
    }

    #[test]
    fn refuses_an_argument_not_in_its_shortest_form() {
        // 1 as a two-byte argument, 23 with a one-byte head, 255 in two
        // bytes, a short text length in four bytes, a map count in eight.
        for bad in [
            &[0x19, 0x00, 0x01][..],
            &[0x18, 0x17],
            &[0x19, 0x00, 0xff],
            &[0x7a, 0, 0, 0, 1, b'a'],
            &[0xbb, 0, 0, 0, 0, 0, 0, 0, 0],
        ] {
            let e = decode(bad).unwrap_err().to_string();
            assert!(e.contains("shortest form"), "{bad:x?}: {e}");
        }
        // The shortest forms decode.
        assert_eq!(decode_all(&[0x18, 0x18]).unwrap(), Value::Int(24));
        assert_eq!(decode_all(&[0x19, 0x01, 0x00]).unwrap(), Value::Int(256));
        assert_eq!(decode_all(&[0x38, 0x18]).unwrap(), Value::Int(-25));
    }

    #[test]
    fn refuses_what_webauthn_never_sends() {
        // Indefinite-length map, a tag, a float, a cut string, a duplicate key.
        for bad in [&[0xbf, 0xff][..], &[0xc0, 0x01], &[0xf9, 0x3c, 0x00], &[0x45, 1, 2], &[0xa2, 0x01, 0x01, 0x01, 0x02]] {
            assert!(decode(bad).is_err(), "{bad:x?}");
        }
        // Nesting past the limit.
        let deep = [vec![0x81; 20], vec![0x00]].concat();
        assert!(decode(&deep).is_err());
        // A huge declared length does not allocate.
        assert!(decode(&[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(decode(&[0x5b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err());
    }
}
