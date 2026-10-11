//! Logical patch lines retain their original terminators and context bytes.
#[derive(Clone)]
struct Line {
    text: String,
    ending: String,
}

pub(crate) struct PatchText {
    lines: Vec<Line>,
    ending: String,
}

impl PatchText {
    pub(crate) fn parse(text: &str) -> Self {
        let mut lines = Vec::new();
        let mut preferred = None;
        let bytes = text.as_bytes();
        let mut start = 0;
        let mut cursor = 0;
        while cursor < bytes.len() {
            let length = match bytes[cursor] {
                b'\r' if bytes.get(cursor + 1) == Some(&b'\n') => 2,
                b'\r' | b'\n' => 1,
                _ => {
                    cursor += 1;
                    continue;
                }
            };
            let ending = text[cursor..cursor + length].to_string();
            preferred.get_or_insert_with(|| ending.clone());
            lines.push(Line {
                text: text[start..cursor].into(),
                ending,
            });
            cursor += length;
            start = cursor;
        }
        if start < text.len() {
            lines.push(Line {
                text: text[start..].into(),
                ending: String::new(),
            });
        }
        Self {
            lines,
            ending: preferred.unwrap_or_else(|| "\n".into()),
        }
    }

    pub(crate) fn texts(&self) -> Vec<String> {
        self.lines.iter().map(|line| line.text.clone()).collect()
    }

    pub(crate) fn replace(&mut self, position: usize, instructions: &[String]) {
        let mut old_offset = 0;
        let mut replacement = Vec::new();
        for instruction in instructions {
            match instruction.as_bytes()[0] {
                b' ' => {
                    replacement.push(self.lines[position + old_offset].clone());
                    old_offset += 1;
                }
                b'-' => old_offset += 1,
                b'+' => replacement.push(Line {
                    text: instruction[1..].into(),
                    ending: self.ending.clone(),
                }),
                _ => unreachable!(),
            }
        }
        self.lines
            .splice(position..position + old_offset, replacement);
    }

    pub(crate) fn contents(self) -> String {
        self.lines
            .into_iter()
            .map(|line| {
                line.text
                    + if line.ending.is_empty() {
                        &self.ending
                    } else {
                        &line.ending
                    }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_preserves_context_bytes_and_mixed_line_endings() {
        let mut file = PatchText::parse("  context  \r\nold\nlast\r");
        file.replace(
            0,
            &[
                " context".into(),
                "-old".into(),
                "+new".into(),
                " last".into(),
            ],
        );
        assert_eq!(file.contents(), "  context  \r\nnew\r\nlast\r");
    }

    #[test]
    fn insertion_uses_existing_style_and_terminates_unterminated_lines() {
        let mut file = PatchText::parse("one\r\ntwo");
        file.replace(2, &["+three".into()]);
        assert_eq!(file.contents(), "one\r\ntwo\r\nthree\r\n");
    }
}
