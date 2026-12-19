/// Attempt to find the sequence of `pattern` lines within `lines` beginning at or after `start`.
/// Matches are attempted with decreasing strictness:
/// 1. Exact line equality
/// 2. `trim_end()` equality
/// 3. `trim()` equality
/// 4. Unicode punctuation normalization + `trim()`
pub(crate) fn seek_sequence(
    lines: &[String],
    pattern: &[String],
    start: usize,
    eof: bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }

    if pattern.len() > lines.len() {
        return None;
    }

    let search_start = if eof && lines.len() >= pattern.len() {
        let eof_start = lines.len() - pattern.len();
        eof_start.max(start)
    } else {
        start
    };

    // Pass 1: exact match
    for i in search_start..=lines.len().saturating_sub(pattern.len()) {
        if lines[i..i + pattern.len()] == *pattern {
            return Some(i);
        }
    }

    // Pass 2: rstrip match
    for i in search_start..=lines.len().saturating_sub(pattern.len()) {
        if pattern
            .iter()
            .enumerate()
            .all(|(p_idx, pat)| lines[i + p_idx].trim_end() == pat.trim_end())
        {
            return Some(i);
        }
    }

    // Pass 3: trim both sides
    for i in search_start..=lines.len().saturating_sub(pattern.len()) {
        if pattern
            .iter()
            .enumerate()
            .all(|(p_idx, pat)| lines[i + p_idx].trim() == pat.trim())
        {
            return Some(i);
        }
    }

    // Pass 4: normalize common Unicode punctuation and whitespace
    fn normalise(s: &str) -> String {
        s.trim()
            .chars()
            .map(|c| match c {
                '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
                | '\u{2212}' => '-',
                '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
                '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
                '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
                | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
                | '\u{3000}' => ' ',
                other => other,
            })
            .collect::<String>()
    }

    (search_start..=lines.len().saturating_sub(pattern.len())).find(|&i| {
        pattern
            .iter()
            .enumerate()
            .all(|(p_idx, pat)| normalise(&lines[i + p_idx]) == normalise(pat))
    })
}

#[cfg(test)]
mod tests {
    use super::seek_sequence;

    fn to_vec(strings: &[&str]) -> Vec<String> {
        strings.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn test_exact_rstrip_trim_and_unicode_matches() {
        assert_eq!(
            seek_sequence(
                &to_vec(&["foo", "bar", "baz"]),
                &to_vec(&["bar", "baz"]),
                0,
                false
            ),
            Some(1)
        );
        assert_eq!(
            seek_sequence(
                &to_vec(&["foo   ", "bar\t\t"]),
                &to_vec(&["foo", "bar"]),
                0,
                false
            ),
            Some(0)
        );
        assert_eq!(
            seek_sequence(
                &to_vec(&["   foo   ", "\tbar"]),
                &to_vec(&["foo", "bar"]),
                0,
                false
            ),
            Some(0)
        );
        assert_eq!(
            seek_sequence(
                &to_vec(&["let s = “hello”—world;"]),
                &to_vec(&["let s = \"hello\"-world;"]),
                0,
                false
            ),
            Some(0)
        );
        assert_eq!(
            seek_sequence(&to_vec(&["one"]), &to_vec(&["one", "two"]), 0, false),
            None
        );
    }
}
