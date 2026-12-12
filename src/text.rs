//! Small text formatting helpers for the UI.

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// `1234567` as `1,234,567`.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

/// Book descriptions are usually HTML fragments. Reduce one to plain text: tags removed,
/// common entities decoded, paragraphs separated by one blank line.
pub fn html_to_text(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find(['<', '&']) {
        text.push_str(&rest[..i]);
        rest = &rest[i..];
        let consumed = if rest.starts_with('<') {
            skip_tag(rest, &mut text)
        } else {
            decode_entity(rest, &mut text)
        };
        if consumed == 0 {
            // A literal `<` or `&`, not markup.
            text.push_str(&rest[..1]);
            rest = &rest[1..];
        } else {
            rest = &rest[consumed..];
        }
    }
    text.push_str(rest);

    let mut out = String::with_capacity(text.len());
    let mut blank_pending = false;
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            blank_pending = !out.is_empty();
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank_pending { "\n\n" } else { "\n" });
        }
        blank_pending = false;
        out.push_str(&line);
    }
    out
}

/// If `s` starts with a tag, return its length, adding a line break for block-level
/// tags. Returns 0 if it isn't a tag.
fn skip_tag(s: &str, out: &mut String) -> usize {
    let name_start = s[1..].trim_start_matches('/');
    if !name_start.starts_with(|c: char| c.is_ascii_alphabetic() || c == '!') {
        return 0;
    }
    let Some(end) = s.find('>') else {
        return 0;
    };
    let name: String = name_start
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    match name.to_ascii_lowercase().as_str() {
        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote" => {
            out.push_str("\n\n")
        }
        "br" | "li" | "tr" => out.push('\n'),
        _ => {}
    }
    end + 1
}

/// If `s` starts with an entity this knows, decode it and return its length, else 0.
fn decode_entity(s: &str, out: &mut String) -> usize {
    let Some(end) = s.find(';').filter(|&e| e <= 10) else {
        return 0;
    };
    let name = &s[1..end];
    let decoded = match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "mdash" => Some('—'),
        "ndash" => Some('–'),
        "hellip" => Some('…'),
        "lsquo" => Some('‘'),
        "rsquo" => Some('’'),
        "ldquo" => Some('“'),
        "rdquo" => Some('”'),
        _ => name
            .strip_prefix('#')
            .and_then(|n| match n.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => n.parse().ok(),
            })
            .and_then(char::from_u32),
    };
    match decoded {
        Some(c) => {
            out.push(c);
            end + 1
        }
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_readable_sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn thousands_separators() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn html_descriptions_become_plain_text() {
        assert_eq!(
            html_to_text("<div><p>Set on <i>Arrakis</i>,&nbsp;a desert   planet.</p>\n<p>Tom &amp; Jerry&#39;s &#x2014; ok</p></div>"),
            "Set on Arrakis, a desert planet.\n\nTom & Jerry's — ok"
        );
        assert_eq!(html_to_text("one<br/>two<br>three"), "one\ntwo\nthree");
    }

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(html_to_text("a < b && c > d; R&D"), "a < b && c > d; R&D");
        assert_eq!(html_to_text("naïve &unknown; <"), "naïve &unknown; <");
        assert_eq!(html_to_text("  first\n\n\n\nsecond  "), "first\n\nsecond");
    }
}
