//! Lines in the format `b3sum` prints and `b3sum -c` checks.
//!
//! `b3sum` escapes a file name that contains a backslash or a newline: the line then starts
//! with a backslash, and inside the name `\` becomes `\\` and a newline becomes `\n`.

/// Format one `b3sum` line (without the trailing newline).
#[must_use]
pub fn line(hash_hex: &str, path: &str) -> String {
    if path.contains(['\\', '\n']) {
        let escaped = path.replace('\\', "\\\\").replace('\n', "\\n");
        format!("\\{hash_hex}  {escaped}")
    } else {
        format!("{hash_hex}  {path}")
    }
}

#[cfg(test)]
mod tests {
    use super::line;

    #[test]
    fn plain_name_is_unescaped() {
        assert_eq!(line("ab", "DCIM/C0001.MP4"), "ab  DCIM/C0001.MP4");
    }

    #[test]
    fn backslash_and_newline_are_escaped() {
        assert_eq!(line("ab", "a\\b\nc"), "\\ab  a\\\\b\\nc");
    }
}
