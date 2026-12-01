//! Small formatting helpers shared by notification modules.

/// Collapse controls and bidi overrides so one event stays on one line.
pub(super) fn one_line(text: &str) -> String {
    text.chars()
        .map(|character| {
            if is_unsafe_control(character) {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// Replace unsafe display controls without changing markup characters.
pub(super) fn notification_plain(text: &str) -> String {
    text.chars()
        .map(|character| {
            if is_unsafe_control(character) {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// Escape notification markup and replace unsafe display controls.
pub(super) fn notification_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            character if is_unsafe_control(character) => escaped.push(' '),
            character => escaped.push(character),
        }
    }
    escaped
}

fn is_unsafe_control(character: char) -> bool {
    character.is_control()
        || ('\u{202A}'..='\u{202E}').contains(&character)
        || ('\u{2066}'..='\u{2069}').contains(&character)
        || ('\u{200B}'..='\u{200F}').contains(&character)
        || character == '\u{061C}'
        || character == '\u{2028}'
        || character == '\u{2029}'
        || character == '\u{FEFF}'
}

#[cfg(test)]
mod tests {
    use super::{notification_plain, notification_text, one_line};

    #[test]
    fn one_line_replaces_controls_and_bidi() {
        assert_eq!(
            one_line("a\nb\0c\u{202E}d\u{2028}e\u{200F}f"),
            "a b c d e f"
        );
    }

    #[test]
    fn notification_plain_keeps_markup_characters() {
        assert_eq!(notification_plain("a < b & c > d"), "a < b & c > d");
        assert_eq!(notification_plain("a\u{1b}[31m"), "a [31m");
    }

    #[test]
    fn notification_text_escapes_markup() {
        assert_eq!(
            notification_text("<a href=\"x\">&</a>"),
            "&lt;a href=\"x\"&gt;&amp;&lt;/a&gt;"
        );
        assert_eq!(
            notification_text("a\u{1b}[31m\u{2066}b\u{061C}c\u{FEFF}d"),
            "a [31m b c d"
        );
    }
}
