use std::{
    error,
    fmt::Display,
    io::{self, Write},
    str::from_utf8,
};

const MAX_BULK: usize = 512 * 1024 * 1024;
const MAX_DEPTH: usize = 512;
const MAX_ARRAY: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Simple(String),            // +OK\r\n
    Error(String),             // -ERR ...\r\n
    Integer(i64),              // :42\r\n
    Bulk(Option<Vec<u8>>),     // $3\r\nfoo\r\n  or  $-1\r\n (null)
    Array(Option<Vec<Value>>), // *2\r\n...    or  *-1\r\n (null)
}

impl Value {
    pub fn encode(&self, out: &mut Vec<u8>) -> io::Result<()> {
        match self {
            Self::Simple(s) => write!(out, "+{s}\r\n"),
            Self::Error(e) => write!(out, "-{e}\r\n"),
            Self::Integer(i) => write!(out, ":{i}\r\n"),
            Self::Bulk(Some(b)) => {
                let len = b.len();
                write!(out, "${len}\r\n")?;
                out.write_all(b)?;
                write!(out, "\r\n")?;
                Ok(())
            }
            Self::Bulk(None) => write!(out, "$-1\r\n"),
            Self::Array(Some(a)) => {
                let len = a.len();
                write!(out, "*{len}\r\n")?;
                for item in a {
                    item.encode(out)?;
                }
                Ok(())
            }
            Self::Array(None) => write!(out, "*-1\r\n"),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum ParseError {
    Incomplete,
    Invalid(String),
}

impl Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Incomplete => write!(f, "incomplete"),
            ParseError::Invalid(msg) => write!(f, "invalid {msg}"),
        }
    }
}

impl error::Error for ParseError {}

fn parse_line(buf: &[u8]) -> Result<(&[u8], usize), ParseError> {
    let end = buf
        .windows(2)
        .position(|w| w == b"\r\n")
        .ok_or(ParseError::Incomplete)?;
    Ok((&buf[..end], end + 2))
}

fn parse_text_line(
    body: &[u8],
    value_type: impl FnOnce(String) -> Value,
) -> Result<(Value, usize), ParseError> {
    let (line, consumed) = parse_line(body)?;
    match from_utf8(line) {
        Ok(s) => Ok((value_type(s.to_string()), consumed)),
        Err(e) => Err(ParseError::Invalid(e.to_string())),
    }
}

fn parse_number_line(body: &[u8]) -> Result<(i64, usize), ParseError> {
    let (line, consumed) = parse_line(body)?;
    match from_utf8(line) {
        Ok(n) => Ok((
            n.parse::<i64>()
                .map_err(|e| ParseError::Invalid(e.to_string()))?,
            consumed,
        )),
        Err(e) => Err(ParseError::Invalid(e.to_string())),
    }
}

fn parse_at(buf: &[u8], depth: usize) -> Result<(Value, usize), ParseError> {
    if depth > MAX_DEPTH {
        return Err(ParseError::Invalid("max depth".to_string()));
    }
    match buf.first() {
        Some(b'+') => {
            parse_text_line(&buf[1..], Value::Simple).map(|(value, consumed)| (value, consumed + 1))
        }
        Some(b'-') => {
            parse_text_line(&buf[1..], Value::Error).map(|(value, consumed)| (value, consumed + 1))
        }
        Some(b':') => parse_number_line(&buf[1..])
            .map(|(value, consumed)| (Value::Integer(value), consumed + 1)),
        Some(b'$') => {
            let (n, consumed) = parse_number_line(&buf[1..])?;
            let start = 1 + consumed;
            if n == -1 {
                return Ok((Value::Bulk(None), start));
            }
            let n = usize::try_from(n).map_err(|e| ParseError::Invalid(e.to_string()))?;
            if n > MAX_BULK {
                return Err(ParseError::Invalid("bulk length too large".to_string()));
            }
            let end = start
                .checked_add(n)
                .ok_or(ParseError::Invalid("bulk length too large".to_string()))?;
            let payload = buf.get(start..end).ok_or(ParseError::Incomplete)?;
            let tail = buf.get(end..end + 2).ok_or(ParseError::Incomplete)?;
            if tail != b"\r\n" {
                return Err(ParseError::Invalid(
                    "bulk string not terminated by CRLF".to_string(),
                ));
            }
            Ok((Value::Bulk(Some(payload.to_vec())), end + 2))
        }
        Some(b'*') => {
            let (n, header) = parse_number_line(&buf[1..])?;
            let mut pos = 1 + header;
            if n == -1 {
                return Ok((Value::Array(None), pos));
            }
            let n = usize::try_from(n).map_err(|e| ParseError::Invalid(e.to_string()))?;
            if n > MAX_ARRAY {
                return Err(ParseError::Invalid("array length too large".to_string()));
            }

            let mut items: Vec<Value> = vec![];
            for _ in 0..n {
                let (item, used) = parse_at(&buf[pos..], depth + 1)?;
                items.push(item);
                pos += used;
            }
            Ok((Value::Array(Some(items)), pos))
        }
        None => Err(ParseError::Incomplete),
        _ => Err(ParseError::Invalid("invalid".to_string())),
    }
}

pub(crate) fn parse(buf: &[u8]) -> Result<(Value, usize), ParseError> {
    parse_at(buf, 0)
}

#[cfg(test)]
mod tests {

    use std::assert_matches;

    use super::*;
    use Value::*;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn gen_text(rng: &mut Rng) -> String {
        (0..rng.below(10))
            .map(|_| (b' ' + rng.below(95) as u8) as char)
            .collect()
    }

    fn gen_bulk(rng: &mut Rng) -> Vec<u8> {
        (0..rng.below(10)).map(|_| rng.next() as u8).collect()
    }

    fn gen_value(rng: &mut Rng, depth: usize) -> Value {
        match rng.below(5) {
            0 => Value::Integer(rng.next() as i64),
            1 => Value::Simple(gen_text(rng)),
            2 => Value::Error(gen_text(rng)),
            3 => {
                if rng.below(4) == 0 {
                    Value::Bulk(None)
                } else {
                    Value::Bulk(Some(gen_bulk(rng)))
                }
            }
            _ => {
                if depth >= 5 || rng.below(5) == 0 {
                    Value::Array(None)
                } else {
                    Value::Array(Some(
                        (0..rng.below(5))
                            .map(|_| gen_value(rng, depth + 1))
                            .collect(),
                    ))
                }
            }
        }
    }

    #[test]
    fn round_trips_random_values() {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        for i in 0..10_000 {
            let v = gen_value(&mut rng, 0);
            let mut bytes = vec![];
            v.encode(&mut bytes).unwrap();
            let len = bytes.len();
            bytes.extend_from_slice(b"+X\r\n");
            assert_eq!(parse(&bytes), Ok((v.clone(), len)), "iteration {i}: {v:?}");
        }
    }

    fn valid_frames() -> Vec<(&'static [u8], Value)> {
        vec![
            (b"+OK\r\n", Simple("OK".to_string())),
            (b"-ERR x\r\n", Error("ERR x".to_string())),
            (b":0\r\n", Integer(0)),
            (b":-1\r\n", Integer(-1)),
            (b":9223372036854775807\r\n", Integer(i64::MAX)),
            (b":-9223372036854775808\r\n", Integer(i64::MIN)),
            (b"$3\r\nfoo\r\n", Bulk(Some(b"foo".to_vec()))),
            (b"$0\r\n\r\n", Bulk(Some(b"".to_vec()))),
            (b"$-1\r\n", Bulk(None)),
            (b"$4\r\na\r\nb\r\n", Bulk(Some(b"a\r\nb".to_vec()))),
            (b"$4\r\n\0\xff\r\n\r\n", Bulk(Some(vec![0, 255, 13, 10]))),
            (b"*0\r\n", Array(Some(vec![]))),
            (b"*-1\r\n", Array(None)),
            (
                b"*2\r\n*1\r\n:1\r\n$-1\r\n",
                Array(Some(vec![Array(Some(vec![Integer(1)])), Bulk(None)])),
            ),
        ]
    }

    #[test]
    fn encodes_correct_resp_value() {
        for (expected, input) in valid_frames() {
            let mut out = vec![];
            input.encode(&mut out).unwrap();
            assert_eq!(out, expected, "{input:?}");
        }
    }

    #[test]
    fn parses_to_correct_resp_value() {
        for (input, expected) in valid_frames() {
            let (out, consumed) = parse(input).unwrap();
            assert_eq!(out, expected, "input being parsed {input:?}");
            assert_eq!(consumed, input.len(), "input being consumed {input:?}");
        }
    }

    #[test]
    fn every_proper_prefix_is_incomplete() {
        for (frame, _) in valid_frames() {
            for i in 0..frame.len() {
                assert_matches!(
                    parse(&frame[..i]),
                    Err(ParseError::Incomplete),
                    "frame {frame:?}, prefix length {i}"
                );
            }
        }
    }

    #[test]
    fn parses_invalid() {
        let cases: &[&[u8]] = &[
            b":\r\n",
            b":-\r\n",
            b":12x\r\n",
            b":99999999999999999999\r\n",
            b"$-2\r\n",
            b"$abc\r\n",
            b"$3\r\nfoobar\r\n",
            b"$9999999999999\r\n",
            b"*-2\r\n",
            b"*abc\r\n",
            b"*9999999999999\r\n",
            b"?foo\r\n",
        ];

        for c in cases {
            assert_matches!(parse(c), Err(ParseError::Invalid(_)), "{c:?}");
        }
    }

    #[test]
    fn parses_incomplete() {
        let cases: &[&[u8]] = &[
            b"",
            b":",
            b":12",
            b":12\r",
            b"$",
            b"$3",
            b"$3\r\n",
            b"$3\r\nfo",
            b"$3\r\nfoo",
            b"$3\r\nfoo\r",
            b"*1\r\n",
            b"*2\r\n:1\r\n",
        ];

        for c in cases {
            assert_matches!(parse(c), Err(ParseError::Incomplete), "{c:?}");
        }
    }

    #[test]
    fn parses_trailing_data() {
        let cases: &[(&[u8], usize)] = &[
            (b"+OK\r\n+NEXT\r\n", 5),
            (b":1\r\n:2\r\n", 4),
            (b"$3\r\nfoo\r\n+OK\r\n", 9),
            (b"*1\r\n:1\r\n:2\r\n", 8),
        ];
        for (c, expected_consumed) in cases {
            let (_, consumed) = parse(c).unwrap();
            assert_eq!(consumed, *expected_consumed);
        }
    }

    fn nested(depth: usize) -> Vec<u8> {
        let mut v = b"*1\r\n".repeat(depth);
        v.extend_from_slice(b":1\r\n");
        v
    }

    #[test]
    fn parse_handles_recursion_depth() {
        assert!(parse(&nested(MAX_DEPTH)).is_ok());
        assert_matches!(parse(&nested(MAX_DEPTH + 1)), Err(ParseError::Invalid(_)));
    }
}
