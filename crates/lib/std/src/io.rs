//! Helpers for reading bounded input.

use std::io::{self, Read};

/// Reads UTF-8 text and returns an error if the input exceeds `max_bytes`.
pub fn read_to_string_limited(reader: impl Read, max_bytes: u64) -> io::Result<String> {
    // One extra byte tells us whether the input fits exactly or would be truncated.
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("input exceeds the {max_bytes}-byte limit"),
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::read_to_string_limited;

    #[test]
    fn checks_byte_limit_and_utf8() {
        for ((input, max_bytes), expected, message) in [
            ((b"".as_slice(), 0), Ok(""), "empty input fits a zero limit"),
            (
                ("é".as_bytes(), 2),
                Ok("é"),
                "UTF-8 at the exact byte limit",
            ),
            (
                ("aé".as_bytes(), 1),
                Err(ErrorKind::FileTooLarge),
                "oversized input ends partway through a character",
            ),
            (
                (b"\xff".as_slice(), 1),
                Err(ErrorKind::InvalidData),
                "in-limit input must be valid UTF-8",
            ),
        ] {
            let result = read_to_string_limited(input, max_bytes);
            assert_eq!(
                result.as_deref().map_err(Error::kind),
                expected,
                "{message}"
            );
        }
    }

    #[test]
    fn stops_reading_after_one_extra_byte() {
        let mut input = b"abcdef".as_slice();

        let error = read_to_string_limited(&mut input, 2).expect_err("input exceeds the limit");

        assert_eq!(error.kind(), ErrorKind::FileTooLarge);
        assert_eq!(input, b"def");
    }
}
