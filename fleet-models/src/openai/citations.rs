//! Citation markers in model text.
//!
//! With web search, some endpoints mark citations in the text itself, as in
//! `\u{e200}cite\u{e202}turn0search1\u{e201}`. The references only mean something to the
//! provider's own interfaces, so they are removed. Markers of other kinds can hold visible text
//! and stay.

const START: char = '\u{e200}';
const END: char = '\u{e201}';
const SEPARATOR: char = '\u{e202}';
const KINDS: [&str; 2] = ["cite", "filecite"];

/// Removes text that streams in parts from its citation markers.
#[derive(Default)]
pub struct Citations {
    held: String,
}

impl Citations {
    /// Returns the part of `delta` that can show now.
    ///
    /// A marker that has not ended yet, and spaces that may come before one, wait for the next
    /// part.
    pub fn push(&mut self, delta: &str) -> String {
        self.held.push_str(delta);
        let held = core::mem::take(&mut self.held);
        let (text, open) = match held.rsplit_once(START) {
            Some((text, marker)) if !marker.contains(END) => (text, Some(marker)),
            _ => (held.as_str(), None),
        };
        let mut shown = strip(text);
        self.held = shown.split_off(shown.trim_end_matches([' ', '\t']).len());
        if let Some(marker) = open {
            self.held.push(START);
            self.held.push_str(marker);
        }
        shown
    }
}

/// Returns `text` without its citation markers and the spaces before them.
pub fn strip(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(START) {
        stripped.push_str(before);
        // A marker ends before the next one starts. Anything else is text.
        let Some((marker, next)) = after
            .split_once(END)
            .filter(|(marker, _)| !marker.contains(START))
        else {
            stripped.push(START);
            rest = after;
            continue;
        };
        let kind = marker.split(SEPARATOR).next().unwrap_or_default();
        if KINDS.contains(&kind) {
            stripped.truncate(stripped.trim_end_matches([' ', '\t']).len());
        } else {
            stripped.push(START);
            stripped.push_str(marker);
            stripped.push(END);
        }
        rest = next;
    }
    stripped.push_str(rest);
    stripped
}

#[cfg(test)]
mod tests {
    use super::Citations;

    #[test]
    fn strip_removes_citations_and_the_spaces_before_them() {
        let text = "MIT will host it. \u{e200}cite\u{e202}turn0news12\u{e201}\n\
                    It purifies qubits \u{e200}cite\u{e202}turn1search0\u{e202}turn1search2\u{e201}.";
        assert_eq!(super::strip(text), "MIT will host it.\nIt purifies qubits.");
    }

    #[test]
    fn strip_keeps_other_markers_and_unfinished_ones() {
        let text = "See \u{e200}entity\u{e202}MIT\u{e201} \u{e200}cite\u{e202}turn0";
        assert_eq!(super::strip(text), text);
        let cut = "Kept \u{e200}cite\u{e202}cut short. More \u{e200}cite\u{e202}turn0\u{e201}.";
        assert_eq!(
            super::strip(cut),
            "Kept \u{e200}cite\u{e202}cut short. More."
        );
    }

    #[test]
    fn streamed_citations_are_removed_across_parts() {
        let mut citations = Citations::default();
        let parts = [
            "It purifies qubits ",
            "\u{e200}cite\u{e202}turn1",
            "search0\u{e201}. Done",
        ];
        let shown = parts.map(|part| citations.push(part));
        assert_eq!(shown, ["It purifies qubits", "", ". Done"]);

        let mut citations = Citations::default();
        let parts = [
            "Kept \u{e200}cite cut short. ",
            "More \u{e200}cite\u{e202}t0\u{e201}.",
        ];
        let shown = parts.map(|part| citations.push(part)).concat();
        assert_eq!(shown, super::strip(&parts.concat()));
    }
}
