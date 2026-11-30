//! Small formatting helpers shared by notification modules.

/// Collapse control characters so one event stays on one log line.
pub(super) fn one_line(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}
